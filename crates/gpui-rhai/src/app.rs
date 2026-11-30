use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

#[cfg(feature = "dev-reload")]
use gpui::KeyBinding;
use gpui::actions;
use gpui::{
    AnyElement, AnyWindowHandle, App, AppContext, Bounds, Context, DispatchPhase, Element,
    ElementId, Entity, FocusHandle, Global, GlobalElementId, InspectorElementId,
    InteractiveElement, IntoElement, LayoutId, MouseButton, MouseDownEvent, ParentElement, Pixels,
    Render, Role, ScrollAnchor, ScrollHandle, SharedString, StatefulInteractiveElement, Styled,
    Subscription, Task, TitlebarOptions, Window, WindowAppearance, WindowBounds, WindowOptions,
    deferred, div, px, rgba, size,
};
use thiserror::Error;

#[cfg(feature = "dev-reload")]
use crate::FileWatcher;
use crate::overlay_element::WindowOverlayCoordinator;
use crate::{
    ActionError, ActionId, AppManifest, AssetData, AssetId, AssetRegistry, CapabilityError,
    CompiledUi, ComponentExportError, ComponentInstancePath, ComponentRegistry,
    ComponentStateSchema, ComponentStyleError, ComponentStyleSheet, DependencyError, Diagnostic,
    DirectoryAssetProvider, DispatchScriptAction, EmbeddedScriptSource, FileScriptSource,
    GpuiNodeRenderer, InMemoryAssetProvider, InteractionState, KeyBindingSpec, LocaleBundle,
    LocaleManager, ModuleCompileCache, ModuleId, MotionPreference, MotionRuntime,
    NodeEventDispatcher, PrimitiveRegistry, ResponsiveError, ResponsiveRuntime,
    RestrictedModuleResolver, RuntimeEngine, RuntimeError, ScriptCallback, ScriptLifecycle,
    ScriptSource, ScriptWindowSpec, SystemAppearance, TextDirection, ThemeManager, ThemeSelection,
    ThemeSnapshot, ThemeTokenOverrides, ThemeVariant, UiRuntimeState, UiValue, ViewportBreakpoints,
    WindowCommand, WindowCommandPolicy, init_text_area, init_text_input, load_component_styles,
    load_locale_source,
};

#[cfg(feature = "dev-reload")]
actions!(gpui_rhai_devtools, [ToggleInspector]);
actions!(gpui_rhai_host, [CopySelectedText, NavigateBack]);

const HOST_KEY_CONTEXT: &str = "GPUIRhaiHost";

type InteractionContractSnapshots =
    BTreeMap<crate::interaction::InteractionOwner, Option<crate::interaction::InteractionContract>>;

#[derive(Default)]
struct ScriptRuntimeInstallation {
    bindings: BTreeMap<(String, Option<String>), ActionId>,
    loaded_fonts: BTreeSet<u64>,
    loaded_font_families: BTreeSet<String>,
    font_names: RefCell<Option<Rc<BTreeSet<String>>>>,
    window_command_owners: BTreeMap<gpui::WindowId, (std::rc::Weak<()>, String)>,
}

impl Global for ScriptRuntimeInstallation {}

/// The font families the text system can resolve, cached per set of fonts
/// loaded through this App's runtime, not per foreground thread or font count.
fn available_font_names(cx: &App) -> Rc<BTreeSet<String>> {
    let installation = cx.try_global::<ScriptRuntimeInstallation>();
    if let Some(installation) = installation
        && let Some(names) = installation.font_names.borrow().as_ref()
    {
        return Rc::clone(names);
    }
    let mut names: BTreeSet<String> = cx.text_system().all_font_names().into_iter().collect();
    if let Some(installation) = installation {
        // The platform accepted these exact payloads. Some text-system
        // inventories omit dynamic faces (the test platform is deliberately
        // empty); retain only families parsed from the real payload metadata.
        names.extend(installation.loaded_font_families.iter().cloned());
        let names = Rc::new(names);
        *installation.font_names.borrow_mut() = Some(Rc::clone(&names));
        names
    } else {
        Rc::new(names)
    }
}

/// Install GPUI Rhai's application-wide input actions once.
pub fn install(cx: &mut App) {
    if cx.has_global::<ScriptRuntimeInstallation>() {
        return;
    }
    init_text_input(cx);
    init_text_area(cx);
    crate::init_document_view(cx);
    crate::markdown_view::init_markdown_view(cx);
    cx.bind_keys([crate::native_shortcut::platform_binding(
        cx,
        "secondary-c",
        CopySelectedText,
        HOST_KEY_CONTEXT,
    )]);
    cx.set_global(ScriptRuntimeInstallation::default());
}

#[derive(Clone, Debug)]
#[allow(clippy::struct_excessive_bools)]
pub struct ScriptViewConfig {
    view_id: String,
    paint_background: bool,
    show_error_banner: bool,
    window_drag_areas: bool,
    error_reporting: ErrorReporting,
    render_islands: Option<bool>,
    /// What the width of the view's root follows: its content (by default),
    /// its window, as [`ScriptApplication`] and script windows lay it out, or
    /// the Host ([`Self::host_sets_width`]).
    root_width: RootWidth,
    focus_indicators: FocusIndicators,
}

/// When a view shows focus indicators: the focus frame of a focused control or
/// container, the keyboard cursor of a list, a focused handle's color. A text
/// field that holds focus always shows its frame, since typing goes there.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FocusIndicators {
    /// After a navigation key (Tab, Shift+Tab, an arrow, Home, End, Page Up,
    /// Page Down, F6) until the next pointer press, as a browser's
    /// `:focus-visible`. A key with Command, Control or Alt, a shortcut, does
    /// not show them.
    #[default]
    Navigation,
    /// Whenever a node holds focus.
    Always,
    /// Never, for an application driven by shortcuts rather than by moving
    /// focus.
    Never,
}

/// A new failure of a mounted view, as [`ScriptViewConfig::on_error`] passes it.
#[derive(Clone, Debug)]
pub struct ScriptErrorReport {
    pub domain: ScriptErrorDomain,
    /// The view, or the script window it opened, that failed.
    pub view_id: String,
    /// What [`ScriptViewHandle::last_error`] returns for it.
    pub message: String,
    /// What [`ScriptViewHandle::last_diagnostic`] returns for it; `None` for
    /// a Host error.
    pub diagnostic: Option<Diagnostic>,
    /// Recoverable native presentation context; does not set `last_error`.
    pub presentation: Option<crate::PresentationDiagnostic>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScriptErrorDomain {
    Transaction,
    Presentation,
}

type ErrorCallback = dyn Fn(&ScriptErrorReport, &mut App);

#[derive(Clone)]
struct ErrorObserver(Rc<ErrorCallback>);

impl std::fmt::Debug for ErrorObserver {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ErrorObserver")
    }
}

/// How a view reports a new failure beyond its banner and `last_error`.
#[derive(Clone, Debug, Default)]
struct ErrorReporting {
    observer: Option<ErrorObserver>,
    stderr: bool,
}

impl ScriptViewConfig {
    #[must_use]
    pub fn new(view_id: impl Into<String>) -> Self {
        Self {
            view_id: view_id.into(),
            paint_background: false,
            show_error_banner: true,
            window_drag_areas: false,
            error_reporting: ErrorReporting::default(),
            render_islands: None,
            root_width: RootWidth::Content,
            focus_indicators: FocusIndicators::Navigation,
        }
    }

    #[must_use]
    pub const fn paint_background(mut self, paint: bool) -> Self {
        self.paint_background = paint;
        self
    }

    /// Control the built-in selectable runtime-error banner for this view.
    ///
    /// Hosts that disable it must surface [`ScriptViewHandle::last_error`]
    /// themselves so failed candidates are not silent.
    #[must_use]
    pub const fn show_error_banner(mut self, show: bool) -> Self {
        self.show_error_banner = show;
        self
    }

    /// Call `observer` once for each new failure of this view: the render,
    /// callback, delivery, effect or reload error that
    /// [`ScriptViewHandle::last_error`] then reports. It runs on the
    /// foreground after the frame that presents the failure, so it may read
    /// the handle; several failures before that frame report the latest, as
    /// `last_error` does. Recoverable image errors also report here with
    /// `domain == Presentation`, deduplicated and bounded to 256 active entries
    /// per view; they do not change `last_error` or roll back a transaction.
    /// Script windows the view opens report through it too.
    #[must_use]
    pub fn on_error(mut self, observer: impl Fn(&ScriptErrorReport, &mut App) + 'static) -> Self {
        self.error_reporting.observer = Some(ErrorObserver(Rc::new(observer)));
        self
    }

    /// Also print each new failure to stderr, as
    /// ``gpui-rhai: view `id`: message``, so an unattended run fails loudly.
    /// Off for an embedded view; [`ScriptApplication`] turns it on.
    #[must_use]
    pub const fn mirror_errors_to_stderr(mut self, mirror: bool) -> Self {
        self.error_reporting.stderr = mirror;
        self
    }

    /// Let `window_drag_area()` nodes in this view move the window. Off by
    /// default, so an embedded view cannot turn its content into a window
    /// control surface; a Host that draws its own title bar (a transparent
    /// `TitlebarOptions`) turns it on for the view that renders the bar.
    #[must_use]
    pub const fn window_drag_areas(mut self, enabled: bool) -> Self {
        self.window_drag_areas = enabled;
        self
    }

    /// Whether frames replay the unchanged parts of the view instead of
    /// building them again (on by default). Turning it off renders every
    /// frame in full, as 0.3.2 did, which also
    /// `GPUI_RHAI_RENDER_ISLANDS=off` does for every view. Script windows
    /// the view opens follow it.
    #[must_use]
    pub const fn render_islands(mut self, enabled: bool) -> Self {
        self.render_islands = Some(enabled);
        self
    }

    /// Tell the view that the Host lays it out at a width its content does
    /// not change, as when it fills a window or a pane the Host sizes. Frames
    /// then also replay the unchanged subtrees whose width follows the
    /// view's, which they cannot otherwise tell from content. Off by default;
    /// [`ScriptApplication`] windows are laid out so.
    #[must_use]
    pub const fn host_sets_width(mut self, fixed: bool) -> Self {
        self.root_width = if fixed {
            RootWidth::Host
        } else {
            RootWidth::Content
        };
        self
    }

    const fn fills_window(mut self) -> Self {
        self.root_width = RootWidth::Window;
        self
    }

    /// When the view shows focus indicators; [`FocusIndicators::Navigation`]
    /// by default. Script windows the view opens follow it.
    #[must_use]
    pub const fn focus_indicators(mut self, indicators: FocusIndicators) -> Self {
        self.focus_indicators = indicators;
        self
    }

    #[must_use]
    pub fn view_id(&self) -> &str {
        &self.view_id
    }
}

#[derive(Clone)]
pub struct ScriptViewHost {
    inner: Rc<RefCell<ScriptViewHostState>>,
}

struct ScriptViewHostState {
    window_id: String,
    overlays: WindowOverlayCoordinator,
    interactions: crate::interaction::WindowInteractionCoordinator,
    interaction_lifecycle: Entity<HostInteractionLifecycle>,
    fallback_focus: FocusHandle,
    views: BTreeMap<String, HostViewRegistration>,
    pending_focus_recovery: Vec<FocusHandle>,
    overlay_viewport: Option<crate::OverlayBounds>,
    native_window: Option<AnyWindowHandle>,
    window_command_owner: Option<NativeWindowCommandOwner>,
    frame_active: bool,
    container_bounds: Option<Bounds<Pixels>>,
    #[allow(dead_code)]
    escape_interceptor: Option<Subscription>,
    #[allow(dead_code)]
    keystroke_observer: Option<Subscription>,
}

struct HostInteractionLifecycle {
    interactions: crate::interaction::WindowInteractionCoordinator,
    activation: Option<Subscription>,
}

struct NativeWindowCommandOwner {
    view_id: String,
    _lease: Rc<()>,
}

struct HostViewRegistration {
    focus: FocusHandle,
    lease: Rc<()>,
    entity: Option<gpui::WeakEntity<ScriptHostView>>,
}

#[derive(Clone)]
struct NativeWindowAuthority {
    window: gpui::WindowId,
    lease: std::rc::Weak<()>,
}

impl NativeWindowAuthority {
    fn is_current(&self, cx: &App) -> bool {
        self.lease.strong_count() > 0
            && cx
                .windows()
                .iter()
                .any(|window| window.window_id() == self.window)
            && cx
                .global::<ScriptRuntimeInstallation>()
                .window_command_owners
                .get(&self.window)
                .is_some_and(|(lease, _)| lease.ptr_eq(&self.lease))
    }
}

impl ScriptViewHost {
    /// Create a themed scrollbar factory for a Host-native surface. `scope`
    /// identifies that surface within this Host and must be stable and unique.
    /// Render it under [`Self::container`] so disappearance and window input
    /// cancel gestures through the Host's shared interaction lifecycle.
    ///
    /// # Errors
    ///
    /// Returns [`ScriptViewError::InvalidId`] for an unsafe scope identifier.
    pub fn scrollbars(
        &self,
        scope: &str,
        theme: &crate::PrimitiveTheme,
    ) -> Result<crate::ScrollbarContext, ScriptViewError> {
        validate_view_id(scope)?;
        Ok(crate::ScrollbarContext::new(
            crate::interaction::InteractionOwner::new(format!("host:{scope}"), "scrollbars"),
            self.interactions(),
            theme,
        ))
    }

    /// Create one interaction/overlay domain, normally one per GPUI window.
    ///
    /// # Errors
    ///
    /// Returns [`ScriptViewError::InvalidId`] for an unsafe window identifier.
    pub fn new(window_id: impl Into<String>, cx: &mut App) -> Result<Self, ScriptViewError> {
        install(cx);
        let window_id = window_id.into();
        validate_view_id(&window_id)?;
        let interactions = crate::interaction::WindowInteractionCoordinator::default();
        let interaction_lifecycle = cx.new(|_| HostInteractionLifecycle {
            interactions: interactions.clone(),
            activation: None,
        });
        let inner = Rc::new(RefCell::new(ScriptViewHostState {
            window_id,
            overlays: WindowOverlayCoordinator::default(),
            interactions,
            interaction_lifecycle,
            fallback_focus: cx.focus_handle(),
            views: BTreeMap::new(),
            pending_focus_recovery: Vec::new(),
            overlay_viewport: None,
            native_window: None,
            window_command_owner: None,
            frame_active: false,
            container_bounds: None,
            escape_interceptor: None,
            keystroke_observer: None,
        }));
        let weak = Rc::downgrade(&inner);
        let interceptor = cx.intercept_keystrokes(move |event, window, cx| {
            DISPATCHING_KEYSTROKE.with(|current| current.replace(Some(event.keystroke.clone())));
            if event.keystroke.key.as_str() != "escape" {
                return;
            }
            let Some(state) = weak.upgrade() else {
                return;
            };
            let interactions = state.borrow().interactions.clone();
            if interactions.cancel_window(window, cx) {
                cx.stop_propagation();
            }
        });
        inner.borrow_mut().escape_interceptor = Some(interceptor);
        // Observers run once the keystroke's dispatch has ended.
        inner.borrow_mut().keystroke_observer = Some(cx.observe_keystrokes(|_, _, _| {
            DISPATCHING_KEYSTROKE.with(|current| current.replace(None));
        }));
        Ok(Self { inner })
    }

    #[must_use]
    pub fn window_id(&self) -> String {
        self.inner.borrow().window_id.clone()
    }

    /// The native window this Host's views are mounted in, once one is.
    pub(crate) fn native_window(&self) -> Option<AnyWindowHandle> {
        self.inner.borrow().native_window
    }

    /// Restrict this Host's overlays to an explicit absolute rectangle.
    ///
    /// # Errors
    ///
    /// Returns [`ScriptViewError::Overlay`] for invalid geometry.
    pub fn set_overlay_viewport(
        &self,
        viewport: crate::OverlayBounds,
    ) -> Result<(), ScriptViewError> {
        crate::OverlayManager::new(viewport)?;
        self.inner.borrow_mut().overlay_viewport = Some(viewport);
        Ok(())
    }

    pub fn use_window_overlay_viewport(&self) {
        self.inner.borrow_mut().overlay_viewport = None;
    }

    /// The placement of the overlay a view rendered with this script key, as
    /// of the last frame; `None` while it is closed or not rendered.
    ///
    /// # Errors
    ///
    /// Returns [`crate::OverlayLookupError::Ambiguous`] when several component
    /// instances in the view declare an overlay with this key; name one with
    /// [`Self::overlay_placement_in`].
    pub fn overlay_placement(
        &self,
        view_id: &str,
        local_id: &str,
    ) -> Result<Option<crate::PlacementResult>, crate::OverlayLookupError> {
        let found = self.inner.borrow().overlays.placements(
            view_id,
            None,
            &crate::OverlayId::new(local_id),
        );
        match found.as_slice() {
            [] => Ok(None),
            [(_, placement)] => Ok(*placement),
            _ => Err(crate::OverlayLookupError::Ambiguous {
                view_id: view_id.to_owned(),
                key: local_id.to_owned(),
                instances: found
                    .iter()
                    .map(|(owner, _)| owner.clone().unwrap_or_default())
                    .collect(),
            }),
        }
    }

    /// The placement of the overlay that one component instance declared with
    /// this key, as of the last frame. `component` is the instance path as
    /// diagnostics print it (`/View[main]/Filter[eu]/Select[region]`).
    #[must_use]
    pub fn overlay_placement_in(
        &self,
        view_id: &str,
        component: &str,
        local_id: &str,
    ) -> Option<crate::PlacementResult> {
        self.inner
            .borrow()
            .overlays
            .placements(view_id, Some(component), &crate::OverlayId::new(local_id))
            .into_iter()
            .find_map(|(_, placement)| placement)
    }

    /// The script overlays open in this Host's views as of the last frame,
    /// bottom to top: the last entry is the topmost. Escape closes the last
    /// one with `dismiss_on_escape`; a modal holds focus while it is the
    /// topmost modal. Overlays declared inside components are listed too
    /// (a Select's `<key>-combobox`, a Dialog in a third-party widget), with
    /// the declaring instance in `owner`. Read it from an action handler or
    /// from the Host's `render`, before the container lays out: while the
    /// container lays out and prepaints, the list is being rebuilt.
    #[must_use]
    pub fn open_overlays(&self) -> Vec<crate::OpenOverlay> {
        self.inner.borrow().overlays.open_overlays()
    }

    /// Close the topmost script overlay that Escape closes, as the
    /// [`Self::container`]'s Escape handler does, and report whether one took
    /// the key. An App-level Escape binding, which GPUI dispatches before any
    /// key-down listener, calls this first and handles Escape itself only when
    /// it returns `false`.
    pub fn dismiss_escape(&self, window: &mut Window, cx: &mut App) -> bool {
        self.overlays().dismiss_escape(window, cx)
    }

    /// Visible controlled scopes. Only the focused scope is eligible for Back.
    #[must_use]
    pub fn navigation_stacks(&self, window: &Window, cx: &App) -> Vec<crate::NavigationStackInfo> {
        let entities = self
            .inner
            .borrow()
            .views
            .values()
            .filter_map(|view| view.entity.clone())
            .collect::<Vec<_>>();
        entities
            .into_iter()
            .filter_map(|entity| entity.upgrade())
            .flat_map(|entity| entity.read(cx).navigation_stacks(window, cx))
            .collect()
    }

    /// Propose a pop to the deepest focused inner stack. False lets the Host
    /// perform its outer Back. Ignored/rejected proposals still own Back.
    pub fn navigate_back(&self, window: &mut Window, cx: &mut App) -> bool {
        let entities = self
            .inner
            .borrow()
            .views
            .values()
            .filter_map(|view| view.entity.clone())
            .collect::<Vec<_>>();
        for entity in entities.into_iter().filter_map(|entity| entity.upgrade()) {
            if entity.update(cx, |view, cx| {
                view.propose_navigation_back("host", window, cx)
            }) {
                return true;
            }
        }
        false
    }

    /// Bind host-approved script actions once at App scope.
    ///
    /// # Errors
    ///
    /// Returns a conflict when another binding already owns the same keys and
    /// context, or an invalid-key error from GPUI conversion.
    pub fn bind_keys(
        &self,
        bindings: impl IntoIterator<Item = KeyBindingSpec>,
        cx: &mut App,
    ) -> Result<(), ScriptViewError> {
        install(cx);
        let bindings = bindings.into_iter().collect::<Vec<_>>();
        let converted = bindings
            .iter()
            .map(|binding| binding.to_gpui(cx))
            .collect::<Result<Vec<_>, _>>()?;
        let mut new = Vec::new();
        {
            let installed = cx.global_mut::<ScriptRuntimeInstallation>();
            for (index, binding) in bindings.iter().enumerate() {
                let key = (binding.keystrokes.clone(), binding.context.clone());
                if let Some(existing) = installed.bindings.get(&key)
                    && existing != &binding.action
                {
                    return Err(ScriptViewError::KeyBindingConflict {
                        keystrokes: binding.keystrokes.clone(),
                        context: binding.context.clone(),
                        existing: existing.clone(),
                        requested: binding.action.clone(),
                    });
                }
                if let std::collections::btree_map::Entry::Vacant(entry) =
                    installed.bindings.entry(key)
                {
                    entry.insert(binding.action.clone());
                    new.push(index);
                }
            }
        }
        cx.bind_keys(new.into_iter().map(|index| converted[index].clone()));
        Ok(())
    }

    #[must_use]
    pub fn container(&self, child: impl IntoElement) -> AnyElement {
        let (fallback, overlays) = {
            let state = self.inner.borrow();
            (state.fallback_focus.clone(), state.overlays.clone())
        };
        let escape_overlays = overlays.clone();
        let child = div()
            .size_full()
            .track_focus(&fallback)
            .on_key_down(move |event, window, cx| {
                if event.keystroke.key.as_str() == "escape"
                    && escape_overlays.dismiss_escape(window, cx)
                {
                    cx.stop_propagation();
                }
            })
            .child(child)
            .child(SharedLayerPortalElement {
                coordinator: overlays,
            })
            .into_any_element();
        ScriptViewHostFrame {
            host: self.clone(),
            child: Some(child),
        }
        .into_any_element()
    }

    fn reserve_view(&self, view_id: &str) -> Result<std::rc::Weak<()>, ScriptViewError> {
        validate_view_id(view_id)?;
        let mut state = self.inner.borrow_mut();
        if state.views.contains_key(view_id) {
            return Err(ScriptViewError::DuplicateView(view_id.to_owned()));
        }
        let fallback = state.fallback_focus.clone();
        let lease = Rc::new(());
        let weak = Rc::downgrade(&lease);
        state.views.insert(
            view_id.to_owned(),
            HostViewRegistration {
                focus: fallback,
                lease,
                entity: None,
            },
        );
        Ok(weak)
    }

    fn attach_view_focus(&self, view_id: &str, focus: FocusHandle) {
        if let Some(entry) = self.inner.borrow_mut().views.get_mut(view_id) {
            entry.focus = focus;
        }
    }

    fn bind_window(
        &self,
        view_id: &str,
        handle: AnyWindowHandle,
        policy: WindowCommandPolicy,
        cx: &mut App,
    ) -> Result<Option<NativeWindowAuthority>, ScriptViewError> {
        let mut state = self.inner.borrow_mut();
        if state
            .native_window
            .is_some_and(|previous| previous.window_id() != handle.window_id())
        {
            return Err(ScriptViewError::WrongNativeWindow(state.window_id.clone()));
        }
        if policy == WindowCommandPolicy::ApplicationOwned {
            if let Some(owner) = &state.window_command_owner {
                return Err(ScriptViewError::WindowCommandOwner {
                    window: state.window_id.clone(),
                    owner: owner.view_id.clone(),
                });
            }
            let owners = &mut cx
                .global_mut::<ScriptRuntimeInstallation>()
                .window_command_owners;
            owners.retain(|_, (lease, _)| lease.strong_count() > 0);
            if let Some((_, owner)) = owners.get(&handle.window_id()) {
                return Err(ScriptViewError::WindowCommandOwner {
                    window: state.window_id.clone(),
                    owner: owner.clone(),
                });
            }
            let lease = Rc::clone(&state.views[view_id].lease);
            owners.insert(
                handle.window_id(),
                (Rc::downgrade(&lease), view_id.to_owned()),
            );
            state.window_command_owner = Some(NativeWindowCommandOwner {
                view_id: view_id.to_owned(),
                _lease: lease,
            });
        }
        state.native_window = Some(handle);
        Ok(
            (policy == WindowCommandPolicy::ApplicationOwned).then(|| NativeWindowAuthority {
                window: handle.window_id(),
                lease: Rc::downgrade(&state.views[view_id].lease),
            }),
        )
    }

    fn unregister_view(&self, view_id: &str, lease: &std::rc::Weak<()>) {
        let mut state = self.inner.borrow_mut();
        if state
            .views
            .get(view_id)
            .is_none_or(|current| !Rc::downgrade(&current.lease).ptr_eq(lease))
        {
            return;
        }
        if state
            .window_command_owner
            .as_ref()
            .is_some_and(|owner| owner.view_id == view_id)
        {
            state.window_command_owner = None;
        }
        if let Some(registration) = state.views.remove(view_id) {
            state.pending_focus_recovery.push(registration.focus);
        }
        state.overlays.remove_view(view_id);
        state.interactions.discard_view(view_id);
    }

    fn quiesce_view(&self, view_id: &str, focus: &FocusHandle, window: &mut Window, cx: &mut App) {
        let (fallback, overlays, interactions) = {
            let state = self.inner.borrow();
            (
                state.fallback_focus.clone(),
                state.overlays.clone(),
                state.interactions.clone(),
            )
        };
        if focus.contains_focused(window, cx) {
            fallback.focus(window, cx);
        }
        overlays.remove_view(view_id);
        interactions.cancel_view(view_id, window, cx);
    }

    fn overlays(&self) -> WindowOverlayCoordinator {
        self.inner.borrow().overlays.clone()
    }

    fn interactions(&self) -> crate::interaction::WindowInteractionCoordinator {
        self.inner.borrow().interactions.clone()
    }

    fn frame_active(&self) -> bool {
        self.inner.borrow().frame_active
    }
}

fn validate_view_id(id: &str) -> Result<(), ScriptViewError> {
    let valid = (1..=64).contains(&id.len())
        && id
            .chars()
            .next()
            .is_some_and(|character| character.is_ascii_alphanumeric())
        && id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '-'));
    if valid {
        Ok(())
    } else {
        Err(ScriptViewError::InvalidId(id.to_owned()))
    }
}

struct ScriptViewHostFrame {
    host: ScriptViewHost,
    child: Option<AnyElement>,
}

thread_local! {
    /// The keystroke GPUI is dispatching, from the Host's interceptor (which
    /// runs before key bindings) until its keystroke observers run.
    static DISPATCHING_KEYSTROKE: RefCell<Option<gpui::Keystroke>> = const { RefCell::new(None) };
}

/// The keystroke being dispatched, if a key dispatch is under way.
pub(crate) fn dispatching_keystroke() -> Option<gpui::Keystroke> {
    DISPATCHING_KEYSTROKE.with(|current| current.borrow().clone())
}

/// Bumped each time a host frame lays out and read by every runtime view's
/// render. gpui-fast draws a view again from its last frame while nothing it
/// read changed; a view that reads this is never drawn from a frame older than
/// the host frame around it, whose layout clears the window registries the
/// view's prepaint fills. Under gpui-pre it is an unobserved global.
#[derive(Default)]
pub(crate) struct HostFrameEpoch(u64);

impl gpui::Global for HostFrameEpoch {}

pub(crate) fn read_host_frame_epoch(cx: &App) {
    let _ = cx.try_global::<HostFrameEpoch>();
}

impl Element for ScriptViewHostFrame {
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
        let lifecycle = self.host.inner.borrow().interaction_lifecycle.clone();
        lifecycle.update(cx, |lifecycle, cx| {
            if lifecycle.activation.is_none() {
                lifecycle.activation = Some(cx.observe_window_activation(
                    window,
                    |lifecycle, window, cx| {
                        if !window.is_window_active() {
                            lifecycle.interactions.cancel_window(window, cx);
                        }
                    },
                ));
            }
        });
        let (overlays, viewport, fallback, pending) = {
            let mut state = self.host.inner.borrow_mut();
            state.frame_active = true;
            let viewport = state
                .overlay_viewport
                .unwrap_or_else(|| crate::OverlayBounds {
                    x: 0.0,
                    y: 0.0,
                    width: f64::from(window.viewport_size().width),
                    height: f64::from(window.viewport_size().height),
                });
            (
                state.overlays.clone(),
                viewport,
                state.fallback_focus.clone(),
                std::mem::take(&mut state.pending_focus_recovery),
            )
        };
        let epoch = cx.default_global::<HostFrameEpoch>();
        epoch.0 = epoch.0.wrapping_add(1);
        overlays.begin_host_frame(viewport);
        self.host.interactions().begin_frame();
        if pending
            .iter()
            .any(|focus| focus.contains_focused(window, cx))
        {
            fallback.focus(window, cx);
        }
        let mut child = self.child.take().expect("host frame lays out once");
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
        self.host.inner.borrow_mut().container_bounds = Some(bounds);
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
        // Event boundaries, unlike prepaint side effects, are replayed by a
        // cached native child. Collect its scroll regions anew for each wheel.
        self.host.interactions().install_wheel_capture_start(window);
        child.paint(window, cx);
        self.host.inner.borrow_mut().frame_active = false;
        let (overlays, interactions, container_bounds) = {
            let state = self.host.inner.borrow();
            (
                state.overlays.clone(),
                state.interactions.clone(),
                state.container_bounds,
            )
        };
        interactions.finish_frame(window, cx);
        interactions.install(window);
        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
            if phase == DispatchPhase::Capture
                && container_bounds.is_some_and(|bounds| bounds.contains(&event.position))
            {
                let _ = overlays.dismiss_outside(event.position, window, cx);
            }
        });
    }
}

#[cfg(feature = "vendor-gpui")]
impl IntoElement for ScriptViewHostFrame {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

struct SharedLayerPortalElement {
    coordinator: WindowOverlayCoordinator,
}

impl Element for SharedLayerPortalElement {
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
        let viewport = self.coordinator.viewport_or_window(window.viewport_size());
        let layers = self.coordinator.take_layer_elements();
        let mut layer = deferred(
            div()
                .absolute()
                .left(pixel_from_f64(viewport.x))
                .top(pixel_from_f64(viewport.y))
                .w(pixel_from_f64(viewport.width))
                .h(pixel_from_f64(viewport.height))
                .children(layers),
        )
        .with_priority(9_000)
        .into_any_element();
        let layout = layer.request_layout(window, cx);
        (layout, layer)
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        layer: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        layer.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        layer: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        layer.paint(window, cx);
    }
}

#[cfg(feature = "vendor-gpui")]
impl IntoElement for SharedLayerPortalElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

#[derive(Clone)]
pub struct ScriptViewHandle(Rc<ScriptViewHandleInner>);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScriptViewState {
    Active,
    Suspended,
    Disposed,
}

#[derive(Clone)]
pub struct ThemeHandle(Entity<ThemeHandleState>);

struct ThemeHandleState {
    snapshot: ThemeSnapshot,
}

impl ThemeHandleState {
    fn replace(&mut self, variant: ThemeVariant) -> bool {
        if self.snapshot.variant == variant {
            return false;
        }
        self.snapshot = ThemeSnapshot::new(self.snapshot.revision.saturating_add(1), variant);
        true
    }
}

impl ThemeHandle {
    fn new(variant: ThemeVariant, cx: &mut App) -> Self {
        Self(cx.new(|_| ThemeHandleState {
            snapshot: ThemeSnapshot::new(1, variant),
        }))
    }

    /// Read the latest effective theme without invoking Rhai.
    #[must_use]
    pub fn snapshot(&self, cx: &App) -> ThemeSnapshot {
        self.0.read(cx).snapshot.clone()
    }

    /// Observe effective-theme changes from application-level host code.
    ///
    /// The returned subscription must be retained for as long as observation is
    /// required.
    pub fn observe(
        &self,
        cx: &mut App,
        mut on_change: impl FnMut(ThemeSnapshot, &mut App) + 'static,
    ) -> Subscription {
        cx.observe(&self.0, move |entity, cx| {
            let snapshot = entity.read(cx).snapshot.clone();
            on_change(snapshot, cx);
        })
    }

    /// Observe effective-theme changes from another GPUI entity.
    ///
    /// This is the ergonomic path for Host-owned chrome: retain the returned
    /// subscription in the observing entity and redraw only that entity.
    pub fn observe_in<T: 'static>(
        &self,
        cx: &mut Context<T>,
        mut on_change: impl FnMut(&mut T, ThemeSnapshot, &mut Context<T>) + 'static,
    ) -> Subscription {
        cx.observe(&self.0, move |owner, entity, cx| {
            let snapshot = entity.read(cx).snapshot.clone();
            on_change(owner, snapshot, cx);
        })
    }

    fn matches(&self, variant: &ThemeVariant, cx: &App) -> bool {
        &self.0.read(cx).snapshot.variant == variant
    }

    fn publish(&self, variant: ThemeVariant, cx: &mut App) {
        self.0.update(cx, |state, cx| {
            if state.replace(variant) {
                cx.notify();
            }
        });
    }
}

/// Drainable execution diagnostics for one mounted script view.
///
/// Taking a snapshot does not invoke Rhai or alter the mounted UI. Timings are
/// drained so benchmark samples never double-count earlier work.
#[derive(Clone, Debug)]
pub struct ScriptViewPerformanceSnapshot {
    pub timings: Vec<crate::ExecutionTiming>,
    pub virtual_collections: Vec<crate::VirtualCollectionMetrics>,
    pub retained_nodes: usize,
    pub dirty_components: usize,
    pub dirty_component_paths: Vec<String>,
    pub pending_virtual_requests: bool,
}

/// Render and commit counters of one mounted view since the last
/// [`ScriptViewHandle::take_render_statistics`], for benchmarks and performance
/// tests. Not a stable interface: fields are added as the runtime counts more.
#[doc(hidden)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ScriptViewRenderStatistics {
    /// Frames that rendered the view.
    pub host_renders: u64,
    /// Time in the view's render, building its elements included.
    pub host_render_time: Duration,
    /// Time turning the retained tree into GPUI elements.
    pub build_time: Duration,
    /// Frames that walked the whole committed tree to sync primitive mounts,
    /// focus and scroll handles and page focus: frames after a commit.
    pub tree_walks: u64,
    /// Polls that ran script work: effects, virtual realization, dirty renders.
    pub polls: u64,
    /// Time in those polls, the application checkpoint included.
    pub poll_time: Duration,
    /// Trees committed.
    pub commits: u64,
    /// Time in each commit phase, summed over the commits, in the order the
    /// phases first ran.
    pub commit_phases: Vec<(&'static str, Duration)>,
    /// Nodes in the committed tree when the statistics were taken.
    pub retained_nodes: usize,
    /// Cache islands replayed from the frame before.
    pub island_hits: u64,
    /// Cache islands embedded cached that rendered.
    pub island_misses: u64,
    /// Cache islands rendered in place.
    pub island_uncached: u64,
    /// Cached island renders whose height differed from the pinned one.
    pub island_drift: u64,
}

/// What a view committed and presented, for comparing two windows that run the
/// same script through the same events. Not a stable interface.
#[doc(hidden)]
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct ScriptViewFrameDigest {
    /// Nodes in the committed tree.
    pub retained_nodes: usize,
    /// Layout, visual and clip bounds of every presented node, in node order.
    pub geometry: Vec<(crate::NodeId, crate::ElementGeometry)>,
    /// The accessibility snapshot of the presented nodes.
    pub accessibility: Vec<crate::AccessibilityNode>,
    /// The focused node and its ancestors, innermost first.
    pub focus_path: Vec<crate::NodeId>,
    /// The offset of every scroll container.
    pub scroll_offsets: Vec<(crate::NodeId, [f32; 2])>,
    /// Every virtual collection's window, scroll position and policies.
    pub virtual_collections: Vec<crate::VirtualCollectionMetrics>,
    /// The view's last error.
    pub last_error: Option<String>,
}

/// The committed tree (generation and revision) and the primitive
/// registrations the per-frame tree walks derived from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DerivedKey {
    generation: crate::ScriptGeneration,
    revision: u64,
    primitives: usize,
}

struct ScriptViewHandleInner {
    entity: Entity<ScriptHostView>,
    theme: ThemeHandle,
    host: ScriptViewHost,
    view_id: String,
    state: Rc<Cell<ScriptViewState>>,
    measured_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    mount_lease: std::rc::Weak<()>,
}

impl Drop for ScriptViewHandleInner {
    fn drop(&mut self) {
        if self.state.get() != ScriptViewState::Disposed {
            self.host.unregister_view(&self.view_id, &self.mount_lease);
        }
    }
}

impl ScriptViewHandle {
    fn require_not_disposed(&self) -> Result<ScriptViewState, ScriptViewError> {
        let state = self.0.state.get();
        if state == ScriptViewState::Disposed {
            Err(ScriptViewError::DisposedView(self.0.view_id.clone()))
        } else {
            Ok(state)
        }
    }

    fn require_active(&self) -> Result<(), ScriptViewError> {
        match self.require_not_disposed()? {
            ScriptViewState::Active => Ok(()),
            ScriptViewState::Suspended => {
                Err(ScriptViewError::SuspendedView(self.0.view_id.clone()))
            }
            ScriptViewState::Disposed => unreachable!(),
        }
    }

    #[must_use]
    pub fn view_id(&self) -> &str {
        &self.0.view_id
    }

    #[must_use]
    pub fn state(&self) -> ScriptViewState {
        self.0.state.get()
    }

    /// Resolve a mounted collection's native scrolling capability. The ID must
    /// belong to this view's component scope; equal keys in other views cannot
    /// resolve here. Resolve again after replacement instead of retaining a
    /// handle to a removed collection.
    ///
    /// # Errors
    /// Returns after suspension or disposal.
    pub fn collection_scroll_handle(
        &self,
        id: &crate::VirtualCollectionId,
        cx: &App,
    ) -> Result<Option<crate::VirtualCollectionScrollHandle>, ScriptViewError> {
        self.require_active()?;
        let view = self.0.entity.read(cx);
        if !id.component.is_within(view.lifecycle.root_path()) {
            return Ok(None);
        }
        Ok(view
            .lifecycle
            .runtime()
            .borrow()
            .virtual_requests
            .scroll_handle(id))
    }

    /// Return a read-only, observable handle to this view's effective theme.
    ///
    /// # Errors
    ///
    /// Returns [`ScriptViewError::DisposedView`] after explicit disposal.
    pub fn theme(&self) -> Result<ThemeHandle, ScriptViewError> {
        self.require_not_disposed()?;
        Ok(self.0.theme.clone())
    }

    /// Read this view's latest effective theme without invoking Rhai.
    ///
    /// # Errors
    ///
    /// Returns [`ScriptViewError::DisposedView`] after explicit disposal.
    pub fn theme_snapshot(&self, cx: &App) -> Result<ThemeSnapshot, ScriptViewError> {
        Ok(self.theme()?.snapshot(cx))
    }

    /// Select this view's app-level theme from trusted Host code.
    ///
    /// # Errors
    ///
    /// Returns after disposal or when the requested theme is unavailable.
    pub fn select_theme(
        &self,
        family: &str,
        variant: &str,
        cx: &mut App,
    ) -> Result<bool, ScriptViewError> {
        self.require_not_disposed()?;
        self.0.entity.update(cx, |view, cx| {
            let changed = view
                .lifecycle
                .runtime()
                .borrow_mut()
                .select_theme_from_host(family, variant)
                .map_err(|error| ScriptViewError::Theme(error.to_string()))?;
            if changed {
                cx.notify();
            }
            Ok(changed)
        })
    }

    /// Select this view's app-level locale from trusted Host code.
    ///
    /// # Errors
    ///
    /// Returns after disposal or when the requested locale is unavailable.
    pub fn select_locale(&self, locale: &str, cx: &mut App) -> Result<bool, ScriptViewError> {
        self.require_not_disposed()?;
        self.0.entity.update(cx, |view, cx| {
            let changed = view
                .lifecycle
                .runtime()
                .borrow_mut()
                .select_locale_from_host(locale)
                .map_err(|error| ScriptViewError::Locale(error.to_string()))?;
            if changed {
                cx.notify();
            }
            Ok(changed)
        })
    }

    /// Replace this view's Host-owned motion preference without resetting state.
    ///
    /// # Errors
    ///
    /// Returns after disposal.
    pub fn set_motion_preference(
        &self,
        preference: MotionPreference,
        cx: &mut App,
    ) -> Result<bool, ScriptViewError> {
        self.require_not_disposed()?;
        self.0.entity.update(cx, |view, cx| {
            let changed = view
                .lifecycle
                .runtime()
                .borrow_mut()
                .set_motion_preference_from_host(preference);
            if changed {
                cx.notify();
            }
            Ok(changed)
        })
    }

    /// Return the last successfully committed declarative tree.
    ///
    /// A failed transaction rolls back, so this is always a committed tree,
    /// never a partial candidate. [`Self::last_error`] reports whether some
    /// script work failed since the last reload or [`Self::clear_error`].
    ///
    /// # Errors
    ///
    /// Returns [`ScriptViewError::DisposedView`] after disposal.
    pub fn root(&self, cx: &App) -> Result<Option<crate::UiNode>, ScriptViewError> {
        self.require_not_disposed()?;
        Ok(self.0.entity.read(cx).lifecycle.root().cloned())
    }

    /// The revision of the view's committed tree. It advances whenever a render
    /// commits, so Host work that depends only on the committed composition
    /// (an audit, a snapshot) can skip frames that merely repaint.
    ///
    /// # Errors
    ///
    /// Returns [`ScriptViewError::DisposedView`] after disposal.
    pub fn committed_revision(&self, cx: &App) -> Result<u64, ScriptViewError> {
        self.require_not_disposed()?;
        Ok(self.0.entity.read(cx).lifecycle.revision())
    }

    /// The path of a file or folder dropped from the operating system, by the
    /// opaque `file` handle its `drop` event gave the script
    /// ([`ScriptView::accept_file_drops`]); `None` for any other handle. A
    /// capability handler, which gets no `App`, uses a clone of
    /// [`crate::UiRuntimeState::dropped_files`] instead.
    ///
    /// # Errors
    ///
    /// Returns [`ScriptViewError::DisposedView`] after disposal.
    pub fn dropped_file_path(
        &self,
        handle: &crate::OpaqueHandle,
        cx: &App,
    ) -> Result<Option<PathBuf>, ScriptViewError> {
        self.require_not_disposed()?;
        Ok(self
            .0
            .entity
            .read(cx)
            .lifecycle
            .runtime()
            .borrow()
            .dropped_files
            .path(handle))
    }

    /// Return the latest mounted-view render, callback, delivery, or reload error.
    ///
    /// A failed transaction rolls back to the last committed tree, and the view
    /// keeps working, so later transactions usually succeed. The error stays
    /// until a successful reload or [`Self::clear_error`]; otherwise a failure
    /// in one event would be gone before anyone could read it.
    ///
    /// # Errors
    ///
    /// Returns [`ScriptViewError::DisposedView`] after disposal.
    pub fn last_error(&self, cx: &App) -> Result<Option<String>, ScriptViewError> {
        self.require_not_disposed()?;
        Ok(self
            .0
            .entity
            .read(cx)
            .last_failure
            .as_ref()
            .map(|failure| failure.message.clone()))
    }

    /// Return structured details for the latest script runtime error.
    ///
    /// Non-script host errors only have a string representation and return
    /// `None` here.
    ///
    /// # Errors
    ///
    /// Returns [`ScriptViewError::DisposedView`] after disposal.
    pub fn last_diagnostic(&self, cx: &App) -> Result<Option<Diagnostic>, ScriptViewError> {
        self.require_not_disposed()?;
        Ok(self
            .0
            .entity
            .read(cx)
            .last_failure
            .as_ref()
            .and_then(|failure| failure.diagnostic.as_deref().cloned()))
    }

    /// Acknowledge the reported error: [`Self::last_error`] returns `None` and
    /// the built-in banner closes until the next failure.
    ///
    /// # Errors
    ///
    /// Returns [`ScriptViewError::DisposedView`] after disposal.
    pub fn clear_error(&self, cx: &mut App) -> Result<(), ScriptViewError> {
        self.require_not_disposed()?;
        self.0.entity.update(cx, |view, cx| {
            if view.last_failure.is_some() {
                view.clear_failure();
                cx.notify();
            }
        });
        Ok(())
    }

    /// What the view committed and presented in its last frame, for comparing
    /// two windows that run the same script. Not a stable interface.
    ///
    /// # Errors
    ///
    /// Returns [`ScriptViewError`] unless the view is active.
    #[doc(hidden)]
    pub fn debug_frame_digest(
        &self,
        window: &Window,
        cx: &App,
    ) -> Result<ScriptViewFrameDigest, ScriptViewError> {
        let accessibility = self.accessibility_snapshot(cx)?.nodes().cloned().collect();
        let view = self.0.entity.read(cx);
        let runtime = view.lifecycle.runtime();
        let runtime = runtime.borrow();
        let geometry = runtime.geometry_for(Some(&view.view_id));
        let retained = view.lifecycle.retained();
        Ok(ScriptViewFrameDigest {
            retained_nodes: retained.len(),
            geometry: retained
                .nodes()
                .map(crate::RetainedNode::id)
                .filter(|node| geometry.is_presented(*node))
                .filter_map(|node| geometry.get(node).map(|bounds| (node, bounds)))
                .collect(),
            accessibility,
            focus_path: view.focus_path(window),
            scroll_offsets: view
                .scroll_handles
                .iter()
                .map(|(node, handle)| {
                    let offset = handle.offset();
                    (*node, [f32::from(offset.x), f32::from(offset.y)])
                })
                .collect(),
            virtual_collections: runtime.virtual_requests.inspect(),
            last_error: view
                .last_failure
                .as_ref()
                .map(|failure| failure.message.clone()),
        })
    }

    /// Render and commit counters since the last call, for benchmarks and
    /// performance tests. Not a stable interface.
    ///
    /// # Errors
    ///
    /// Returns [`ScriptViewError::DisposedView`] after disposal.
    #[doc(hidden)]
    pub fn take_render_statistics(
        &self,
        cx: &mut App,
    ) -> Result<ScriptViewRenderStatistics, ScriptViewError> {
        self.require_not_disposed()?;
        Ok(self.0.entity.update(cx, |view, _| {
            let commits = view.lifecycle.take_commit_statistics();
            let mut statistics = std::mem::take(&mut view.render_statistics);
            statistics.commits = commits.commits;
            statistics.commit_phases = commits.phases;
            statistics.retained_nodes = view.lifecycle.retained().len();
            let islands = std::mem::take(&mut *view.islands.counters.borrow_mut());
            // Islands render after the view, as part of its frame.
            statistics.host_render_time += islands.render_time;
            statistics.build_time += islands.render_time;
            statistics.island_hits = islands.hits;
            statistics.island_misses = islands.misses;
            statistics.island_uncached = islands.uncached;
            statistics.island_drift = islands.drift;
            statistics
        }))
    }

    /// Drain execution timings and snapshot retained/virtual metrics.
    ///
    /// # Errors
    ///
    /// Returns [`ScriptViewError::DisposedView`] after disposal.
    pub fn take_performance_snapshot(
        &self,
        cx: &mut App,
    ) -> Result<ScriptViewPerformanceSnapshot, ScriptViewError> {
        self.require_not_disposed()?;
        Ok(self.0.entity.update(cx, |view, _| {
            let (
                virtual_collections,
                dirty_components,
                dirty_component_paths,
                pending_virtual_requests,
            ) = {
                let runtime_handle = view.lifecycle.runtime();
                let runtime = runtime_handle.borrow();
                (
                    runtime.virtual_requests.inspect(),
                    runtime.dirty_components().len(),
                    runtime
                        .dirty_components()
                        .iter()
                        .map(ToString::to_string)
                        .collect(),
                    runtime.has_virtual_requests(),
                )
            };
            ScriptViewPerformanceSnapshot {
                timings: std::mem::take(&mut view.timings),
                virtual_collections,
                retained_nodes: view.lifecycle.retained().len(),
                dirty_components,
                dirty_component_paths,
                pending_virtual_requests,
            }
        }))
    }

    /// Read one mounted native hot value without invoking Rhai.
    ///
    /// # Errors
    ///
    /// Returns after disposal or when the signal is stale.
    pub fn read_signal(
        &self,
        signal: &crate::NativeSignal,
        cx: &App,
    ) -> Result<crate::SignalValue, ScriptViewError> {
        self.require_not_disposed()?;
        Ok(self
            .0
            .entity
            .read(cx)
            .lifecycle
            .runtime()
            .borrow()
            .signals
            .read(signal)?)
    }

    /// Update one mounted native hot value on the GPUI foreground thread.
    ///
    /// This repaints signal-bound properties without running a Rhai component.
    ///
    /// # Errors
    ///
    /// Returns after disposal or for stale/type-incompatible values.
    pub fn write_signal(
        &self,
        signal: &crate::NativeSignal,
        value: crate::SignalValue,
        cx: &mut App,
    ) -> Result<bool, ScriptViewError> {
        self.require_not_disposed()?;
        self.0.entity.update(cx, |view, cx| {
            let changed = view
                .lifecycle
                .runtime()
                .borrow_mut()
                .signals
                .write(signal, value)?;
            if changed {
                cx.notify();
            }
            Ok::<_, ScriptViewError>(changed)
        })
    }

    /// Replace one registered Rust-owned collection on the GPUI foreground thread.
    ///
    /// Only components that read this collection are marked dirty. The
    /// replacement is immutable and can be prepared away from the Rhai runtime.
    ///
    /// # Errors
    ///
    /// Returns after disposal or when the collection name is unknown.
    pub fn replace_native_collection(
        &self,
        name: &str,
        collection: crate::NativeCollection,
        cx: &mut App,
    ) -> Result<bool, ScriptViewError> {
        self.require_not_disposed()?;
        self.0.entity.update(cx, |view, cx| {
            let changed = view
                .lifecycle
                .runtime()
                .borrow_mut()
                .replace_native_collection_from_host(name, collection)?;
            if changed {
                cx.notify();
            }
            Ok::<_, ScriptViewError>(changed)
        })
    }

    /// Register a new Rust-owned collection on an already mounted view.
    ///
    /// The name must not already exist. Registration marks the view root dirty;
    /// an active view rerenders on the next foreground cycle, while a suspended
    /// view consumes the collection when it resumes.
    ///
    /// # Errors
    ///
    /// Returns after disposal or for an unsafe/duplicate collection name.
    pub fn register_native_collection(
        &self,
        name: &str,
        collection: crate::NativeCollection,
        cx: &mut App,
    ) -> Result<(), ScriptViewError> {
        self.require_not_disposed()?;
        self.0.entity.update(cx, |view, cx| {
            let root = view.lifecycle.root_path().clone();
            view.lifecycle
                .runtime()
                .borrow_mut()
                .register_native_collection_from_host(&root, name, collection)?;
            if view.state.get() == ScriptViewState::Active {
                cx.notify();
            }
            Ok::<_, ScriptViewError>(())
        })
    }

    /// Register a Host-owned document after mount, invalidating only components
    /// that previously attempted to read this name. No preallocated pool is needed.
    ///
    /// # Errors
    /// Returns after disposal or for an invalid/duplicate name.
    pub fn register_native_text_document(
        &self,
        name: &str,
        document: crate::NativeTextDocument,
        cx: &mut App,
    ) -> Result<(), ScriptViewError> {
        self.require_not_disposed()?;
        self.0.entity.update(cx, |view, cx| {
            view.lifecycle
                .runtime()
                .borrow_mut()
                .register_native_text_document_from_host(name, document)?;
            if view.state.get() == ScriptViewState::Active {
                cx.notify();
            }
            Ok::<_, ScriptViewError>(())
        })
    }

    /// Release this name's registry ownership. In-flight viewers retain their
    /// immutable snapshot safely; stop referring to the name before releasing it.
    /// The boolean reports whether readers were invalidated; a successful
    /// `false` result still released the registry's snapshot.
    ///
    /// # Errors
    /// Returns after disposal or for an unknown name.
    pub fn release_native_text_document(
        &self,
        name: &str,
        cx: &mut App,
    ) -> Result<bool, ScriptViewError> {
        self.require_not_disposed()?;
        self.0.entity.update(cx, |view, cx| {
            let changed = view
                .lifecycle
                .runtime()
                .borrow_mut()
                .release_native_text_document_from_host(name)?;
            if changed {
                cx.notify();
            }
            Ok::<_, ScriptViewError>(changed)
        })
    }

    /// Replace one registered Host-owned text document revision.
    ///
    /// Only components that read this document are invalidated. The immutable
    /// text snapshot may be prepared on a background thread before publication.
    ///
    /// # Errors
    ///
    /// Returns after disposal or when the document name is unknown.
    pub fn replace_native_text_document(
        &self,
        name: &str,
        document: crate::NativeTextDocument,
        cx: &mut App,
    ) -> Result<bool, ScriptViewError> {
        self.require_not_disposed()?;
        self.0.entity.update(cx, |view, cx| {
            let changed = view
                .lifecycle
                .runtime()
                .borrow_mut()
                .replace_native_text_document_from_host(name, document)?;
            if changed {
                cx.notify();
            }
            Ok::<_, ScriptViewError>(changed)
        })
    }

    /// Append `text` to one registered Host-owned document as its next revision
    /// (the same identity, the following revision): a streamed reply sends each
    /// chunk instead of the whole text so far. A `MarkdownViewer` reading it then
    /// prepares only the last block and the new text, not the whole reply.
    ///
    /// # Errors
    ///
    /// Returns after disposal, when the document name is unknown, or when its
    /// revision cannot advance.
    pub fn append_native_text_document(
        &self,
        name: &str,
        text: &str,
        cx: &mut App,
    ) -> Result<bool, ScriptViewError> {
        self.require_not_disposed()?;
        self.0.entity.update(cx, |view, cx| {
            let changed = view
                .lifecycle
                .runtime()
                .borrow_mut()
                .append_native_text_document_from_host(name, text)?;
            if changed {
                cx.notify();
            }
            Ok::<_, ScriptViewError>(changed)
        })
    }

    /// Return the measured embedding element.
    ///
    /// # Errors
    ///
    /// Returns [`ScriptViewError::DisposedView`] after explicit disposal.
    pub fn element(&self) -> Result<AnyElement, ScriptViewError> {
        self.require_active()?;
        Ok(MeasuredScriptViewElement {
            entity: self.0.entity.clone(),
            measured_bounds: Rc::clone(&self.0.measured_bounds),
        }
        .into_any_element())
    }

    /// Return the measured view as a zero-basis, shrinkable host flex item.
    ///
    /// Use this as the direct child of a Rust flex row or column. It prevents
    /// horizontally scrollable script content from contributing an automatic
    /// min-content width that expands the surrounding host layout.
    ///
    /// # Errors
    ///
    /// Returns [`ScriptViewError::DisposedView`] after explicit disposal.
    pub fn flex_item(&self) -> Result<AnyElement, ScriptViewError> {
        Ok(div()
            .flex_1()
            .min_w(px(0.0))
            .min_h(px(0.0))
            .debug_selector(|| format!("gpui-rhai-flex-item:{}", self.view_id()))
            .child(self.element()?)
            .into_any_element())
    }

    pub(crate) fn host_slot_item(&self) -> Result<AnyElement, ScriptViewError> {
        let item = self.flex_item()?;
        if self.0.host.frame_active() {
            Ok(item)
        } else {
            Ok(self.0.host.container(item))
        }
    }

    /// Quiesce this retained view without discarding script or native UI state.
    ///
    /// # Errors
    ///
    /// Returns after disposal or when a suspend hook/effect cleanup fails.
    pub fn suspend(&self, window: &mut Window, cx: &mut App) -> Result<bool, ScriptViewError> {
        match self.require_not_disposed()? {
            ScriptViewState::Suspended => return Ok(false),
            ScriptViewState::Active => {}
            ScriptViewState::Disposed => unreachable!(),
        }
        self.0
            .entity
            .update(cx, |view, cx| view.suspend_view(window, cx))
    }

    /// Atomically resume a suspended view before returning it to Host layout.
    ///
    /// # Errors
    ///
    /// Returns after disposal or when pending delivery, resume hook, reload, or
    /// the first restored render fails. A compensable failure leaves the view
    /// suspended; failed compensation disposes and quarantines the view.
    pub fn resume(&self, cx: &mut App) -> Result<bool, ScriptViewError> {
        match self.require_not_disposed()? {
            ScriptViewState::Active => return Ok(false),
            ScriptViewState::Suspended => {}
            ScriptViewState::Disposed => unreachable!(),
        }
        self.0.entity.update(cx, ScriptHostView::resume_view)
    }

    /// Dispose this view immediately. The operation is idempotent.
    ///
    /// # Errors
    ///
    /// Returns an entity update error only if GPUI has already released the
    /// underlying view unexpectedly.
    pub fn dispose(&self, cx: &mut App) -> Result<(), ScriptViewError> {
        if self.0.state.get() == ScriptViewState::Disposed {
            return Ok(());
        }
        self.0.entity.update(cx, |view, cx| {
            view.release_view();
            cx.notify();
        });
        self.0
            .host
            .unregister_view(&self.0.view_id, &self.0.mount_lease);
        cx.refresh_windows();
        Ok(())
    }

    /// Focus this view's stable root handle.
    ///
    /// # Errors
    ///
    /// Returns [`ScriptViewError::DisposedView`] after disposal.
    pub fn focus(&self, window: &mut Window, cx: &mut App) -> Result<(), ScriptViewError> {
        self.require_active()?;
        let focus = self.0.entity.update(cx, |view, _| {
            view.navigation_focus_epoch = view.navigation_focus_epoch.wrapping_add(1);
            view.host_focus.clone()
        });
        focus.focus(window, cx);
        Ok(())
    }

    /// Audit the committed composition with the rules of this view's profile
    /// (`ui/profile.rhai` or [`ScriptView::profile_source`]). With no
    /// profile the result is empty.
    ///
    /// # Errors
    ///
    /// Returns after disposal.
    pub fn composition_audit(&self, cx: &App) -> Result<Vec<crate::AuditFinding>, ScriptViewError> {
        let rules = self
            .0
            .entity
            .read(cx)
            .lifecycle
            .runtime()
            .borrow()
            .audit_rules
            .clone();
        self.composition_audit_with(&rules, cx)
    }

    /// Controls the committed layout cuts off where nothing scrolls, or lays
    /// over one another: a check for reading scales and narrow windows, not
    /// yet a composition rule. Hidden and unstable.
    ///
    /// # Errors
    ///
    /// Returns after disposal.
    #[doc(hidden)]
    pub fn debug_unreachable_controls(&self, cx: &App) -> Result<Vec<String>, ScriptViewError> {
        self.require_active()?;
        let view = self.0.entity.read(cx);
        let geometry = view
            .lifecycle
            .runtime()
            .borrow()
            .geometry_for(Some(&view.view_id));
        Ok(crate::composition_audit::unreachable_controls(
            view.lifecycle.retained(),
            &geometry,
        ))
    }

    /// Audit the committed composition with an explicit rule set.
    ///
    /// # Errors
    ///
    /// Returns after disposal.
    pub fn composition_audit_with(
        &self,
        rules: &crate::AuditRules,
        cx: &App,
    ) -> Result<Vec<crate::AuditFinding>, ScriptViewError> {
        self.require_active()?;
        let theme = self.theme_snapshot(cx)?.variant;
        let view = self.0.entity.read(cx);
        let geometry = view
            .lifecycle
            .runtime()
            .borrow()
            .geometry_for(Some(&view.view_id));
        let direction = {
            let runtime = view.lifecycle.runtime();
            let runtime = runtime.borrow();
            let root = view.lifecycle.root_path();
            runtime
                .locale
                .as_ref()
                .and_then(|locale| locale.direction(Some(&view.window_id), Some(root)).ok())
                .unwrap_or(TextDirection::LeftToRight)
        };
        // Enumerating system fonts costs about 100 ms, so it happens only when
        // the font rule is on, and once per set of loaded fonts.
        let fonts = rules
            .contains(crate::AuditRule::UnresolvedFont)
            .then(|| available_font_names(cx));
        Ok(crate::composition_audit::audit(
            &crate::composition_audit::AuditInputs {
                tree: view.lifecycle.retained(),
                geometry: &geometry,
                theme: &theme,
                rules,
                available_fonts: fonts.as_deref(),
                direction,
            },
        ))
    }

    /// Snapshot the retained semantic tree and last committed geometry.
    ///
    /// # Errors
    ///
    /// Returns after disposal or for an invalid retained semantic graph.
    pub fn accessibility_snapshot(
        &self,
        cx: &App,
    ) -> Result<crate::AccessibilityTree, ScriptViewError> {
        self.require_active()?;
        let view = self.0.entity.read(cx);
        let geometry = view
            .lifecycle
            .runtime()
            .borrow()
            .geometry_for(Some(&view.view_id));
        let mut tree = crate::AccessibilityTree::from_committed(
            view.lifecycle.semantics(),
            view.lifecycle.retained(),
            &geometry,
            true,
        );
        tree.apply_primitive_projections(
            view.primitives
                .accessibility_projections(view.lifecycle.retained(), cx),
        );
        if let Some(failure) = &view.last_failure {
            let chart_error = failure.diagnostic.as_ref().is_some_and(|diagnostic| {
                diagnostic
                    .source
                    .as_deref()
                    .is_some_and(|source| source.starts_with("charts/"))
                    || diagnostic
                        .component
                        .as_deref()
                        .is_some_and(|component| component.contains("/Chart["))
            });
            tree.mark_runtime_error(&failure.message, chart_error);
        }
        Ok(tree)
    }

    #[cfg(all(
        target_os = "macos",
        any(feature = "offscreen-pre", feature = "offscreen-fast")
    ))]
    pub(crate) fn pointer_aim(
        &self,
        node: crate::NodeId,
        cx: &App,
    ) -> Option<crate::offscreen::PointerAim> {
        let view = self.0.entity.read(cx);
        view.lifecycle
            .runtime()
            .borrow()
            .geometry_for(Some(&view.view_id))
            .pointer_aim(node)
    }

    /// Snapshot the stable language-neutral automation tree.
    ///
    /// # Errors
    ///
    /// Returns after disposal or for an invalid retained semantic graph.
    pub fn automation_snapshot(
        &self,
        cx: &App,
    ) -> Result<crate::AutomationSnapshot, ScriptViewError> {
        Ok(crate::AutomationSnapshot::from_accessibility(
            &self.accessibility_snapshot(cx)?,
        ))
    }

    /// Execute one automation command on the GPUI foreground thread.
    ///
    /// Dispatch and action commands use the mounted production handlers;
    /// deterministic time advance requires an injected controllable clock.
    ///
    /// # Errors
    ///
    /// Returns after disposal, for locator/command failures, or runtime errors.
    pub fn automate(
        &self,
        command: crate::AutomationCommand,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<crate::AutomationResult, ScriptViewError> {
        self.require_active()?;
        match command {
            crate::AutomationCommand::Snapshot => Ok(crate::AutomationResult::Snapshot {
                snapshot: self.automation_snapshot(cx)?,
            }),
            crate::AutomationCommand::Query { locator } => {
                let view = self.0.entity.read(cx);
                let geometry = view
                    .lifecycle
                    .runtime()
                    .borrow()
                    .geometry_for(Some(&view.view_id));
                let mut tree = crate::AccessibilityTree::from_committed(
                    view.lifecycle.semantics(),
                    view.lifecycle.retained(),
                    &geometry,
                    true,
                );
                tree.apply_primitive_projections(
                    view.primitives
                        .accessibility_projections(view.lifecycle.retained(), cx),
                );
                let id = crate::automation::resolve_locator(&tree, &locator)?;
                let node = tree
                    .node(id)
                    .ok_or_else(|| crate::AutomationError::StaleTarget(id.get()))?;
                Ok(crate::AutomationResult::Node {
                    node: Box::new(crate::AutomationNode::from(node)),
                })
            }
            command => self
                .0
                .entity
                .update(cx, |view, cx| view.execute_automation(command, window, cx)),
        }
    }

    /// Return the last successfully committed retained diff report.
    ///
    /// # Errors
    ///
    /// Returns after disposal.
    pub fn reconcile_report(&self, cx: &App) -> Result<crate::ReconcileReport, ScriptViewError> {
        self.require_not_disposed()?;
        Ok(self
            .0
            .entity
            .read(cx)
            .lifecycle
            .retained()
            .last_report()
            .clone())
    }

    /// Focus a mounted retained element without invoking Rhai.
    ///
    /// # Errors
    ///
    /// Returns after disposal, for a stale ref, or when the ref has no active
    /// GPUI focus handle.
    pub fn focus_element(
        &self,
        reference: &crate::ElementRef,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<(), ScriptViewError> {
        self.require_active()?;
        let handle = self.0.entity.update(cx, |view, _| {
            let node = view
                .lifecycle
                .runtime()
                .borrow()
                .element_refs
                .resolve(reference)?;
            let handle = view
                .focus_handles
                .get(&node)
                .filter(|_| view.lifecycle.retained().is_page_visible(node))
                .cloned()
                .ok_or_else(|| {
                    ScriptViewError::ElementRef(crate::ElementRefError::Stale(
                        reference.id().clone(),
                    ))
                })?;
            view.navigation_focus_epoch = view.navigation_focus_epoch.wrapping_add(1);
            Ok::<_, ScriptViewError>(handle)
        })?;
        handle.focus(window, cx);
        Ok(())
    }

    #[cfg(feature = "dev-reload")]
    /// Open or close this view's isolated development inspector.
    ///
    /// # Errors
    ///
    /// Returns [`ScriptViewError::DisposedView`] after disposal.
    pub fn set_inspector_open(&self, open: bool, cx: &mut App) -> Result<(), ScriptViewError> {
        self.require_active()?;
        self.0.entity.update(cx, |view, cx| {
            view.inspector_open = open;
            cx.notify();
        });
        Ok(())
    }
}

struct MeasuredScriptViewElement {
    entity: Entity<ScriptHostView>,
    measured_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
}

impl Element for MeasuredScriptViewElement {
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
        let mut child = self.entity.clone().into_any_element();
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
        child.prepaint(window, cx);
        if self.measured_bounds.get() != Some(bounds) {
            self.measured_bounds.set(Some(bounds));
            let view = self.entity.downgrade();
            window.defer(cx, move |_, cx| {
                let _ = view.update(cx, |view, cx| view.set_content_bounds(bounds, cx));
            });
        }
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

/// The root width (`f32` bits) a build of a view's content anchored its
/// islands on, and whether it pinned one of them to a measured height.
struct ContentAnchor {
    width: u32,
    pinned: Rc<Cell<bool>>,
}

/// The content of a view a Host sizes, built with its islands anchored on the
/// width its root laid out at last frame. A Host that resizes the view without
/// resizing the window changes that width only in layout: when the root lays
/// out at another width and an island was pinned to a height measured at the
/// old one, the content is built again for the new width and laid out in place
/// of the first build, so no frame shows the old heights.
struct ReanchoredContent {
    child: AnyElement,
    /// The root width (`f32` bits) the build anchored on.
    width: u32,
    pinned: Rc<Cell<bool>>,
    laid_out_width: Rc<Cell<Option<u32>>>,
    view: gpui::WeakEntity<ScriptHostView>,
    frame: Rc<HostFrame>,
}

impl Element for ReanchoredContent {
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
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let width = f32::from(bounds.size.width).to_bits();
        self.laid_out_width.set(Some(width));
        if width != self.width
            && self.pinned.get()
            && let Some(view) = self.view.upgrade()
        {
            let frame = Rc::clone(&self.frame);
            let (mut content, _) = view.update(cx, |view, cx| {
                view.build_content(&frame, Some(width), window, cx)
            });
            content.layout_as_root(bounds.size.into(), window, cx);
            content.prepaint_at(bounds.origin, window, cx);
            self.child = content;
            return;
        }
        self.child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.paint(window, cx);
    }
}

#[cfg(feature = "vendor-gpui")]
impl IntoElement for ReanchoredContent {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

#[cfg(feature = "vendor-gpui")]
impl IntoElement for MeasuredScriptViewElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

pub trait ScriptViewExtension {
    /// Register custom primitives or engine APIs before scripts compile.
    ///
    /// # Errors
    ///
    /// Returns an application-facing extension diagnostic.
    fn configure_engine(&self, _engine: &mut RuntimeEngine) -> Result<(), String> {
        Ok(())
    }

    /// Change the Rhai engine itself before scripts compile, for what [`RuntimeEngine`] does
    /// not cover: disable a keyword (`disable_symbol("eval")`), replace a standard-library
    /// function by registering one with the same name and parameter types (each overload,
    /// such as `sleep(i64)` and `sleep(f64)`, separately), or route `print` and `debug`
    /// (`on_print`, `on_debug`). The runtime calls it on every engine it builds for the view
    /// (preparation, each script window and each dev-reload candidate), after every
    /// extension's [`Self::configure_engine`].
    ///
    /// The runtime restricts nothing itself: scripts get Rhai's standard library as
    /// `rhai::Engine::new()` sets it up. The operation budget runs in the engine's
    /// `on_progress` callback, so replacing that callback removes the budget.
    ///
    /// # Errors
    ///
    /// Returns an application-facing extension diagnostic.
    fn configure_rhai_engine(&self, _engine: &mut rhai::Engine) -> Result<(), String> {
        Ok(())
    }

    /// Register and activate capabilities or stores before lifecycle init.
    ///
    /// # Errors
    ///
    /// Returns an application-facing extension diagnostic.
    fn configure_runtime(&self, _runtime: &mut UiRuntimeState) -> Result<(), String> {
        Ok(())
    }

    /// Declare resources owned by each script window, such as window stores.
    /// This runs once before that window's lifecycle `init`.
    ///
    /// # Errors
    ///
    /// Returns an application-facing extension diagnostic.
    fn configure_window(
        &self,
        _window_id: &str,
        _runtime: &mut UiRuntimeState,
    ) -> Result<(), String> {
        Ok(())
    }

    /// Runs with the application at each delivery poll of a mounted view
    /// (within a frame while it is active), for platform work a capability
    /// handler queued: handlers get no `App`. `window` is the view's native
    /// window. [`crate::system::SystemServices`] posts notifications here.
    fn poll(&self, _window: Option<AnyWindowHandle>, _cx: &mut App) {}
}

/// Every extension's [`ScriptViewExtension::configure_engine`], then every
/// [`ScriptViewExtension::configure_rhai_engine`], on one engine built for the view.
fn configure_extension_engine(
    extensions: &[Box<dyn ScriptViewExtension>],
    engine: &mut RuntimeEngine,
) -> Result<(), String> {
    for extension in extensions {
        extension.configure_engine(engine)?;
    }
    for extension in extensions {
        extension.configure_rhai_engine(engine.engine_mut())?;
    }
    Ok(())
}

fn motion_preference_from_env() -> MotionPreference {
    std::env::var("GPUI_RHAI_REDUCED_MOTION")
        .ok()
        .as_deref()
        .map_or(MotionPreference::Normal, parse_motion_preference)
}

fn parse_motion_preference(value: &str) -> MotionPreference {
    if matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "reduce" | "reduced"
    ) {
        MotionPreference::Reduced
    } else {
        MotionPreference::Normal
    }
}

#[derive(Clone, Copy, Default)]
struct ScriptExecutionPolicy {
    operation_limit: Option<u64>,
    expression_depth_limits: Option<(usize, usize)>,
}

impl ScriptExecutionPolicy {
    fn apply(self, engine: &mut RuntimeEngine) {
        if let Some(limit) = self.operation_limit {
            engine.set_operation_limit(limit);
        }
        if let Some((global, functions)) = self.expression_depth_limits {
            engine.set_expression_depth_limits(global, functions);
        }
    }
}

/// Where a [`ScriptView`] reads its `ui/` tree.
enum UiSource {
    /// An entry script, or a `ui` directory whose `app.toml` names the entry.
    Files(PathBuf),
    /// A tree `gpui-rhai-build` compiled into the binary.
    Embedded(&'static crate::EmbeddedUi),
    /// Sources the Host supplies in memory.
    Sources(Box<UiSources>),
}

/// In-memory sources: the parts of a `ui/` directory.
pub(crate) struct UiSources {
    pub(crate) entry: ModuleId,
    pub(crate) scripts: EmbeddedScriptSource,
    pub(crate) theme_source: String,
    pub(crate) component_style_source: Option<String>,
    pub(crate) locales: Vec<(String, String)>,
    pub(crate) themes: Vec<(String, String)>,
    pub(crate) manifest: AppManifest,
    pub(crate) assets: BTreeMap<String, AssetData>,
    pub(crate) profile_source: Option<String>,
}

impl UiSources {
    pub(crate) fn new(
        entry: ModuleId,
        scripts: EmbeddedScriptSource,
        theme_source: String,
    ) -> Self {
        Self {
            manifest: AppManifest::new(entry.clone()),
            entry,
            scripts,
            theme_source,
            component_style_source: None,
            locales: Vec::new(),
            themes: Vec::new(),
            assets: BTreeMap::new(),
            profile_source: None,
        }
    }
}

/// A script view: its `ui/` tree and the Host's configuration.
///
/// [`script_view!`](crate::script_view) reads the files of the crate's `ui/`
/// directory in a debug build and the copy `gpui-rhai-build` embedded in a
/// release build, so a Host writes one mount. [`ScriptView::files`],
/// [`ScriptView::embedded`] and [`ScriptView::sources`] choose explicitly.
pub struct ScriptView {
    source: UiSource,
    /// An option that supplies in-memory sources, used on another source.
    misplaced_source_option: Option<&'static str>,
    ui_override_env: Option<String>,
    development: bool,
    motion_preference: MotionPreference,
    motion_quality: crate::MotionQuality,
    extensions: Vec<Box<dyn ScriptViewExtension>>,
    key_bindings: Vec<KeyBindingSpec>,
    viewport_breakpoints: ViewportBreakpoints,
    calendar_clock: crate::CalendarClock,
    wall_clock: crate::WallClock,
    runtime_clock: Option<crate::RuntimeClock>,
    fonts: Vec<crate::FontSource>,
    token_base: Option<String>,
    theme_token_overrides: ThemeTokenOverrides,
    execution_policy: ScriptExecutionPolicy,
    accept_file_drops: bool,
    #[cfg(feature = "experimental-backend")]
    experimental_script_backend: Option<Rc<dyn crate::ExperimentalScriptBackend>>,
    #[cfg(feature = "grain-backend")]
    grain_modules: bool,
}

impl ScriptView {
    fn with_source(source: UiSource, development: bool) -> Self {
        Self {
            source,
            misplaced_source_option: None,
            ui_override_env: None,
            development,
            motion_preference: motion_preference_from_env(),
            motion_quality: crate::MotionQuality::High,
            extensions: Vec::new(),
            key_bindings: Vec::new(),
            viewport_breakpoints: ViewportBreakpoints::default(),
            calendar_clock: crate::CalendarClock::default(),
            wall_clock: crate::WallClock::default(),
            runtime_clock: None,
            fonts: Vec::new(),
            token_base: None,
            theme_token_overrides: ThemeTokenOverrides::default(),
            execution_policy: ScriptExecutionPolicy::default(),
            accept_file_drops: false,
            #[cfg(feature = "experimental-backend")]
            experimental_script_backend: None,
            #[cfg(feature = "grain-backend")]
            grain_modules: false,
        }
    }

    /// Read the `ui/` tree from disk: `path` is the entry script, or a `ui`
    /// directory whose `app.toml` names it. Development (hot reload) is on in
    /// a debug build with the `dev-reload` feature.
    #[must_use]
    pub fn files(path: impl Into<PathBuf>) -> Self {
        Self::with_source(
            UiSource::Files(path.into()),
            cfg!(feature = "dev-reload") && cfg!(debug_assertions),
        )
    }

    /// Read the tree `gpui-rhai-build` compiled into the binary.
    #[must_use]
    pub fn embedded(ui: &'static crate::EmbeddedUi) -> Self {
        Self::with_source(UiSource::Embedded(ui), false)
    }

    /// Run sources the Host supplies in memory: the entry module, the modules
    /// it may import and the primary theme. [`Self::theme_sources`],
    /// [`Self::locale_sources`], [`Self::asset_sources`],
    /// [`Self::component_styles`], [`Self::profile_source`] and
    /// [`Self::manifest`] add the other parts of a `ui/` directory.
    #[must_use]
    pub fn sources(
        entry: ModuleId,
        scripts: EmbeddedScriptSource,
        theme_source: impl Into<String>,
    ) -> Self {
        Self::with_source(
            UiSource::Sources(Box::new(UiSources::new(
                entry,
                scripts,
                theme_source.into(),
            ))),
            false,
        )
    }

    /// Read the `ui/` tree from the files at the path in environment variable
    /// `name` when it is set, whatever the source. [`script_view!`](crate::script_view)
    /// honors `GPUI_RHAI_UI` in a debug build; a release build honors a
    /// variable only when the Host names one here, since swapping the scripts
    /// of a signed application is a way to inject code into it.
    #[must_use]
    pub fn ui_override_env(mut self, name: impl Into<String>) -> Self {
        self.ui_override_env = Some(name.into());
        self
    }

    /// Let a `DropZone` that lists the `os.files` payload type take files and
    /// folders the operating system drags in. Off by default. The script's
    /// `drop` event carries an opaque handle for each, never its path; the Host
    /// turns one back into the path with [`crate::DroppedFiles::path`] on
    /// [`crate::UiRuntimeState::dropped_files`].
    #[must_use]
    pub const fn accept_file_drops(mut self, accept: bool) -> Self {
        self.accept_file_drops = accept;
        self
    }

    /// Install an opt-in experimental script execution backend before compiling.
    #[cfg(feature = "experimental-backend")]
    #[must_use]
    pub fn experimental_script_backend(
        mut self,
        backend: Rc<dyn crate::ExperimentalScriptBackend>,
    ) -> Self {
        self.experimental_script_backend = Some(backend);
        self
    }

    /// Evaluate imported modules through Rhai Grain before compiling the entry script.
    #[cfg(feature = "grain-backend")]
    #[must_use]
    pub const fn grain_modules(mut self, enabled: bool) -> Self {
        self.grain_modules = enabled;
        self
    }

    fn sources_option(mut self, option: &'static str, apply: impl FnOnce(&mut UiSources)) -> Self {
        match &mut self.source {
            UiSource::Sources(sources) => apply(sources),
            UiSource::Files(_) | UiSource::Embedded(_) => {
                self.misplaced_source_option.get_or_insert(option);
            }
        }
        self
    }

    /// Install an application profile (`profile() -> map`) whose audit rules
    /// [`ScriptViewHandle::composition_audit`] applies. In-memory sources only.
    #[must_use]
    pub fn profile_source(self, source: impl Into<String>) -> Self {
        let source = source.into();
        self.sources_option("profile_source", |sources| {
            sources.profile_source = Some(source);
        })
    }

    /// The locales (name, source) of in-memory sources.
    #[must_use]
    pub fn locale_sources(self, locales: impl IntoIterator<Item = (String, String)>) -> Self {
        let locales = locales.into_iter().collect();
        self.sources_option("locale_sources", |sources| sources.locales = locales)
    }

    /// The additional themes (name, source) of in-memory sources.
    #[must_use]
    pub fn theme_sources(self, themes: impl IntoIterator<Item = (String, String)>) -> Self {
        let themes = themes.into_iter().collect();
        self.sources_option("theme_sources", |sources| sources.themes = themes)
    }

    /// Install one application-wide typed component stylesheet. In-memory
    /// sources only.
    #[must_use]
    pub fn component_styles(self, source: impl Into<String>) -> Self {
        let source = source.into();
        self.sources_option("component_styles", |sources| {
            sources.component_style_source = Some(source);
        })
    }

    /// The application manifest of in-memory sources.
    #[must_use]
    pub fn manifest(self, manifest: AppManifest) -> Self {
        self.sources_option("manifest", |sources| sources.manifest = manifest)
    }

    /// The `app` asset namespace of in-memory sources.
    #[must_use]
    pub fn asset_sources(self, assets: impl IntoIterator<Item = (String, AssetData)>) -> Self {
        let assets = assets.into_iter().collect();
        self.sources_option("asset_sources", |sources| sources.assets = assets)
    }

    /// Use this token base source instead of the tree's `tokens.rhai`.
    #[must_use]
    pub fn token_base(mut self, source: impl Into<String>) -> Self {
        self.token_base = Some(source.into());
        self
    }

    /// Reload changed sources while the view runs (with the `dev-reload`
    /// feature). Files only.
    #[must_use]
    pub const fn development(mut self, enabled: bool) -> Self {
        self.development = enabled;
        self
    }
    #[must_use]
    pub const fn motion_preference(mut self, preference: MotionPreference) -> Self {
        self.motion_preference = preference;
        self
    }

    #[must_use]
    pub const fn motion_quality(mut self, quality: crate::MotionQuality) -> Self {
        self.motion_quality = quality;
        self
    }

    #[must_use]
    pub fn extension(mut self, extension: impl ScriptViewExtension + 'static) -> Self {
        self.extensions.push(Box::new(extension));
        self
    }

    #[must_use]
    pub fn key_binding(mut self, binding: KeyBindingSpec) -> Self {
        self.key_bindings.push(binding);
        self
    }

    #[must_use]
    pub const fn viewport_breakpoints(mut self, breakpoints: ViewportBreakpoints) -> Self {
        self.viewport_breakpoints = breakpoints;
        self
    }

    #[must_use]
    pub fn calendar_clock(mut self, clock: crate::CalendarClock) -> Self {
        self.calendar_clock = clock;
        self
    }

    /// Inject a presentation wall clock, independent from animation and calendar clocks.
    #[must_use]
    pub fn wall_clock(mut self, clock: crate::WallClock) -> Self {
        self.wall_clock = clock;
        self
    }

    #[must_use]
    pub fn runtime_clock(mut self, clock: crate::RuntimeClock) -> Self {
        self.runtime_clock = Some(clock);
        self
    }

    #[must_use]
    pub fn font_source(mut self, font: crate::FontSource) -> Self {
        self.fonts.push(font);
        self
    }

    #[must_use]
    pub fn font_sources(mut self, fonts: impl IntoIterator<Item = crate::FontSource>) -> Self {
        self.fonts.extend(fonts);
        self
    }

    /// Apply host-owned user preferences to every theme loaded by this view.
    #[must_use]
    pub fn theme_token_overrides(mut self, overrides: ThemeTokenOverrides) -> Self {
        self.theme_token_overrides = overrides;
        self
    }

    /// Raise or lower the per-execution script operation budget for this
    /// view's scripts. Omitting this builder keeps the runtime's built-in
    /// 1,000,000-operation budget; hosts that run known one-shot cacheable
    /// script phases may raise it. The limit is applied to every engine
    /// instantiated for this view, including hot-reload candidates and
    /// additional windows.
    /// Zero normalizes to one. This quota does not promise a frame time or
    /// preempt native Rust work. Trusted extensions run after builder policy.
    #[must_use]
    pub fn operation_limit(mut self, limit: u64) -> Self {
        self.execution_policy.operation_limit = Some(limit);
        self
    }

    /// Set trusted parser depth limits; default global=64/function=64.
    /// Zero normalizes to one. Builder policy is applied before trusted
    /// extensions, which may override it; the same ordering applies to children.
    #[must_use]
    pub fn expression_depth_limits(mut self, global: usize, functions: usize) -> Self {
        self.execution_policy.expression_depth_limits = Some((global, functions));
        self
    }

    /// Read, compile, initialize, and render the app before opening GPUI.
    ///
    /// # Errors
    ///
    /// Returns [`ScriptViewError`] for source I/O, compilation, lifecycle, or
    /// initial rendering failures, or an in-memory source option used on
    /// another source.
    pub fn prepare(mut self) -> Result<PreparedScriptView, ScriptViewError> {
        if let Some(option) = self.misplaced_source_option {
            return Err(ScriptViewError::SourceOption(option));
        }
        if let Some(path) = self
            .ui_override_env
            .as_deref()
            .and_then(std::env::var_os)
            .filter(|path| !path.is_empty())
        {
            self.source = UiSource::Files(PathBuf::from(path));
        }
        match std::mem::replace(&mut self.source, UiSource::Files(PathBuf::new())) {
            UiSource::Files(path) => {
                let entry = file_entry(path)?;
                self.prepare_files(entry)
            }
            UiSource::Embedded(ui) => {
                let tree = ui.tree()?;
                if self.token_base.is_none() {
                    self.token_base = tree.token_base;
                }
                self.fonts.extend(tree.fonts);
                self.prepare_sources(tree.sources)
            }
            UiSource::Sources(sources) => self.prepare_sources(*sources),
        }
    }

    /// The runtime state every source starts from: motion, breakpoints,
    /// clocks and key bindings from the builder.
    fn base_runtime_state(&self) -> UiRuntimeState {
        let mut runtime_state = UiRuntimeState::new();
        runtime_state.motions = MotionRuntime::new(self.motion_preference);
        runtime_state.motions.set_quality(self.motion_quality);
        runtime_state.responsive = ResponsiveRuntime::new(self.viewport_breakpoints);
        runtime_state.calendar_clock = self.calendar_clock.clone();
        runtime_state.wall_clock = self.wall_clock.clone();
        runtime_state.clock = self.runtime_clock.clone().unwrap_or_default();
        runtime_state.key_bindings.clone_from(&self.key_bindings);
        runtime_state
    }

    // Only hot reload keeps the theme layers, to rebuild themes from them.
    #[cfg_attr(not(feature = "dev-reload"), allow(clippy::needless_pass_by_value))]
    fn window_factory(
        &self,
        program: WindowProgram,
        runtime: Rc<RefCell<UiRuntimeState>>,
        extensions: Rc<Vec<Box<dyn ScriptViewExtension>>>,
        theme: &ThemeVariant,
        theme_layers: ThemeLayers,
    ) -> Rc<ScriptWindowFactory> {
        #[cfg(not(feature = "dev-reload"))]
        let _ = &theme_layers;
        Rc::new(ScriptWindowFactory {
            program: RefCell::new(program),
            runtime,
            extensions,
            theme: theme.clone(),
            #[cfg(feature = "dev-reload")]
            theme_layers: RefCell::new(theme_layers),
            show_error_banner: Cell::new(true),
            error_reporting: RefCell::new(ErrorReporting::default()),
            render_islands: Cell::new(None),
            focus_indicators: Cell::new(FocusIndicators::Navigation),
            execution_policy: self.execution_policy,
            accept_file_drops: self.accept_file_drops,
            #[cfg(feature = "dev-reload")]
            development: self.development,
        })
    }

    fn prepare_files(mut self, entry: PathBuf) -> Result<PreparedScriptView, ScriptViewError> {
        let source = fs::read_to_string(&entry).map_err(|source| ScriptViewError::Io {
            path: entry.clone(),
            source,
        })?;
        let extensions = Rc::new(std::mem::take(&mut self.extensions));
        let mut engine = RuntimeEngine::new();
        self.execution_policy.apply(&mut engine);
        self.apply_experimental_backend(&mut engine);
        configure_extension_engine(&extensions, &mut engine).map_err(ScriptViewError::Extension)?;
        let theme_layers = file_theme_layers(
            engine.engine(),
            &entry,
            self.token_base.as_deref(),
            &self.theme_token_overrides,
        )?;
        let (ui_root, theme_path, theme) = load_primary_file_theme(&engine, &entry, &theme_layers)?;
        let style_path = ui_root.join("styles.rhai");
        let mut fonts = std::mem::take(&mut self.fonts);
        fonts.extend(load_file_fonts(&ui_root.join("fonts"))?);
        crate::validate_font_sources(&fonts)?;
        let manifest = load_file_manifest(&ui_root, &entry)?;
        let (module_cache, compiled) = engine.with_program_preparation(|engine| {
            let module_cache = configure_file_modules(
                engine,
                &ui_root,
                &entry,
                &theme_path,
                &style_path,
                #[cfg(feature = "grain-backend")]
                self.grain_modules,
            )?;
            let compiled =
                engine.compile_self_contained_named(&entry.to_string_lossy(), &source)?;
            Ok::<_, ScriptViewError>((module_cache, compiled))
        })?;
        #[cfg(not(feature = "dev-reload"))]
        let _ = &module_cache;
        let component_exports = engine.component_exports()?;
        let component_renderers = engine.component_renderer_snapshot()?;
        manifest.validate_components(&component_exports)?;
        let component_styles =
            load_file_component_styles(engine.engine(), &style_path, &component_exports)?;
        let state_schema = engine.root_state_schema(&compiled)?;
        let mut runtime_state = self.base_runtime_state();
        runtime_state.locale = load_locale_directory(engine.engine(), &ui_root.join("locales"))?;
        let themes = load_theme_directory(
            engine.engine(),
            &ui_root.join("themes"),
            &theme,
            &theme_layers,
        )?;
        validate_component_tokens(&themes, &component_exports)?;
        runtime_state.theme = Some(themes);
        runtime_state.audit_rules = load_file_profile(engine.engine(), &ui_root)?.audit;
        runtime_state.replace_component_styles_from_host(component_styles);
        register_file_assets(&runtime_state, &ui_root)?;
        preload_component_assets(&runtime_state, &component_exports)?;
        preload_lucide_icons(&runtime_state, file_lucide_icons(&ui_root)?)?;
        for extension in extensions.iter() {
            extension
                .configure_runtime(&mut runtime_state)
                .map_err(ScriptViewError::Extension)?;
        }
        manifest.activate(&mut runtime_state.capabilities)?;
        let runtime = Rc::new(RefCell::new(runtime_state));
        let program = WindowProgram {
            compiled: compiled.clone(),
            state_schema: state_schema.clone(),
            component_exports,
            component_renderers,
        };
        let factory = self.window_factory(program, runtime, extensions, &theme, theme_layers);
        Ok(PreparedScriptView {
            engine,
            theme,
            entry,
            ui_root,
            theme_path,
            style_path,
            development: self.development,
            factory,
            executor_clock: self.runtime_clock.is_none(),
            key_bindings: self.key_bindings,
            fonts,
            #[cfg(feature = "dev-reload")]
            module_cache,
        })
    }

    #[cfg_attr(
        not(feature = "experimental-backend"),
        allow(unused_variables, clippy::unused_self)
    )]
    fn apply_experimental_backend(&self, engine: &mut RuntimeEngine) {
        #[cfg(feature = "experimental-backend")]
        if let Some(backend) = self.experimental_script_backend.clone() {
            engine.set_experimental_script_backend(Some(backend));
        }
    }

    #[cfg_attr(not(feature = "grain-backend"), allow(clippy::unused_self))]
    fn configure_module_resolver(
        &self,
        resolver: RestrictedModuleResolver,
    ) -> RestrictedModuleResolver {
        #[cfg(feature = "grain-backend")]
        if self.grain_modules {
            return resolver.with_grain();
        }
        resolver
    }

    fn prepare_sources(
        mut self,
        sources: UiSources,
    ) -> Result<PreparedScriptView, ScriptViewError> {
        crate::validate_font_sources(&self.fonts)?;
        let entry = sources.scripts.load(&sources.entry)?;
        validate_manifest_entry(&sources.manifest, &sources.entry)?;
        let extensions = Rc::new(std::mem::take(&mut self.extensions));
        let mut engine = RuntimeEngine::new();
        self.execution_policy.apply(&mut engine);
        self.apply_experimental_backend(&mut engine);
        configure_extension_engine(&extensions, &mut engine).map_err(ScriptViewError::Extension)?;
        let theme_layers = embedded_theme_layers(
            engine.engine(),
            self.token_base.as_deref(),
            &self.theme_token_overrides,
        )?;
        let theme = load_theme_with_overrides(
            engine.engine(),
            "<embedded-theme>",
            &sources.theme_source,
            &theme_layers,
        )?;
        let resolver = self
            .configure_module_resolver(RestrictedModuleResolver::from_source(&sources.scripts)?);
        engine.set_module_resolver(resolver);
        let compiled = engine.with_program_preparation(|engine| {
            preload_component_modules(engine, sources.scripts.module_ids())?;
            engine
                .compile_self_contained_named(sources.entry.as_str(), &entry.source)
                .map_err(ScriptViewError::from)
        })?;
        let component_exports = engine.component_exports()?;
        let component_renderers = engine.component_renderer_snapshot()?;
        sources.manifest.validate_components(&component_exports)?;
        let component_styles = sources.component_style_source.map_or_else(
            || Ok(ComponentStyleSheet::default()),
            |source| {
                load_component_styles(
                    engine.engine(),
                    "<embedded-component-styles>",
                    &source,
                    &component_exports,
                )
            },
        )?;
        let state_schema = engine.root_state_schema(&compiled)?;
        let mut runtime_state = self.base_runtime_state();
        runtime_state.locale = load_embedded_locales(engine.engine(), sources.locales)?;
        runtime_state.theme = Some(validated_themes(
            load_embedded_themes(engine.engine(), sources.themes, &theme, &theme_layers)?,
            &component_exports,
        )?);
        runtime_state.replace_component_styles_from_host(component_styles);
        if let Some(source) = &sources.profile_source {
            runtime_state.audit_rules =
                crate::load_profile_source(engine.engine(), "<embedded-profile>", source)
                    .map_err(ScriptViewError::Extension)?
                    .audit;
        }
        let lucide = sources
            .assets
            .keys()
            .filter_map(|asset| asset.strip_prefix("lucide/"))
            .map(ToOwned::to_owned)
            .collect::<Vec<_>>();
        if !sources.assets.is_empty() {
            runtime_state
                .assets
                .register("app", InMemoryAssetProvider::new(sources.assets))?;
        }
        preload_component_assets(&runtime_state, &component_exports)?;
        preload_lucide_icons(&runtime_state, lucide)?;
        for extension in extensions.iter() {
            extension
                .configure_runtime(&mut runtime_state)
                .map_err(ScriptViewError::Extension)?;
        }
        sources.manifest.activate(&mut runtime_state.capabilities)?;
        let runtime = Rc::new(RefCell::new(runtime_state));
        let program = WindowProgram {
            compiled: compiled.clone(),
            state_schema: state_schema.clone(),
            component_exports,
            component_renderers,
        };
        let factory = self.window_factory(program, runtime, extensions, &theme, theme_layers);
        Ok(PreparedScriptView {
            engine,
            theme,
            entry: PathBuf::new(),
            ui_root: PathBuf::new(),
            theme_path: PathBuf::new(),
            style_path: PathBuf::new(),
            development: self.development,
            factory,
            executor_clock: self.runtime_clock.is_none(),
            key_bindings: self.key_bindings,
            fonts: self.fonts,
            #[cfg(feature = "dev-reload")]
            module_cache: ModuleCompileCache::new(),
        })
    }
}

/// The entry script at `path`: the file itself, or in a directory the module
/// its `app.toml` names.
fn file_entry(path: PathBuf) -> Result<PathBuf, ScriptViewError> {
    if !path.is_dir() {
        return Ok(path);
    }
    let manifest_path = path.join("app.toml");
    let source = fs::read_to_string(&manifest_path).map_err(|source| ScriptViewError::Io {
        path: manifest_path,
        source,
    })?;
    let manifest: AppManifest =
        toml::from_str(&source).map_err(|error| ScriptViewError::Manifest(error.to_string()))?;
    Ok(path.join(format!("{}.rhai", manifest.entry)))
}

fn load_embedded_locales(
    engine: &rhai::Engine,
    sources: Vec<(String, String)>,
) -> Result<Option<LocaleManager>, ScriptViewError> {
    let mut bundles = sources
        .into_iter()
        .map(|(name, source)| {
            load_locale_source(engine, &name, &source)
                .map_err(|error| ScriptViewError::Locale(error.to_string()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    bundles.sort_by(|left, right| left.locale.cmp(&right.locale));
    if bundles.is_empty() {
        return Ok(None);
    }
    let fallback = bundles
        .iter()
        .find(|bundle| bundle.locale == "en")
        .unwrap_or(&bundles[0])
        .locale
        .clone();
    Ok(Some(
        LocaleManager::new(bundles, fallback.clone(), fallback)
            .map_err(|error| ScriptViewError::Locale(error.to_string()))?,
    ))
}

fn load_embedded_themes(
    engine: &rhai::Engine,
    sources: Vec<(String, String)>,
    primary: &ThemeVariant,
    overrides: &ThemeLayers,
) -> Result<ThemeManager, ScriptViewError> {
    let mut variants = BTreeMap::from([(
        (primary.family.clone(), primary.name.clone()),
        primary.clone(),
    )]);
    for (name, source) in sources {
        let variant = load_theme_with_overrides(engine, &name, &source, overrides)?;
        insert_theme_variant(&mut variants, variant)?;
    }
    theme_manager(variants.into_values(), primary)
}

fn module_id_from_path(root: &Path, path: &Path) -> Result<ModuleId, ScriptViewError> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| ScriptViewError::ModulePath(path.to_path_buf()))?;
    let id = relative
        .with_extension("")
        .components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    Ok(ModuleId::parse(id)?)
}

fn load_file_manifest(root: &Path, entry: &Path) -> Result<AppManifest, ScriptViewError> {
    let path = root.join("app.toml");
    let source = fs::read_to_string(&path).map_err(|source| ScriptViewError::Io {
        path: path.clone(),
        source,
    })?;
    let manifest: AppManifest =
        toml::from_str(&source).map_err(|error| ScriptViewError::Manifest(error.to_string()))?;
    let entry = module_id_from_path(root, entry)?;
    validate_manifest_entry(&manifest, &entry)?;
    Ok(manifest)
}

fn load_primary_file_theme(
    engine: &RuntimeEngine,
    entry: &Path,
    overrides: &ThemeLayers,
) -> Result<(PathBuf, PathBuf, ThemeVariant), ScriptViewError> {
    let root = entry
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let path = root.join("theme.rhai");
    let source = fs::read_to_string(&path).map_err(|source| ScriptViewError::Io {
        path: path.clone(),
        source,
    })?;
    let theme =
        load_theme_with_overrides(engine.engine(), &path.to_string_lossy(), &source, overrides)?;
    Ok((root, path, theme))
}

fn load_file_component_styles(
    engine: &rhai::Engine,
    path: &Path,
    components: &ComponentRegistry,
) -> Result<ComponentStyleSheet, ScriptViewError> {
    match fs::read_to_string(path) {
        Ok(source) => Ok(load_component_styles(
            engine,
            &path.to_string_lossy(),
            &source,
            components,
        )?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(ComponentStyleSheet::default())
        }
        Err(source) => Err(ScriptViewError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn configure_file_modules(
    engine: &mut RuntimeEngine,
    root: &Path,
    entry: &Path,
    theme: &Path,
    styles: &Path,
    #[cfg(feature = "grain-backend")] grain_modules: bool,
) -> Result<ModuleCompileCache, ScriptViewError> {
    let modules = discover_modules(root, entry, theme, styles)?;
    let source = FileScriptSource::new(root, modules)?;
    let mut cache = ModuleCompileCache::new();
    cache.refresh(engine.engine(), &source, source.module_ids())?;
    let resolver = RestrictedModuleResolver::from_source_with_cache(&source, &cache)?;
    #[cfg(feature = "grain-backend")]
    let resolver = if grain_modules {
        resolver.with_grain()
    } else {
        resolver
    };
    engine.set_module_resolver(resolver);
    preload_component_modules(engine, source.module_ids())?;
    Ok(cache)
}

fn preload_component_modules(
    engine: &mut RuntimeEngine,
    modules: impl IntoIterator<Item = ModuleId>,
) -> Result<(), ScriptViewError> {
    let imports = modules
        .into_iter()
        .filter(|id| {
            ["components/", "layouts/", "patterns/"]
                .iter()
                .any(|category| id.as_str().starts_with(category))
        })
        .enumerate()
        .map(|(index, id)| format!("import \"{id}\" as component_{index};"))
        .collect::<Vec<_>>()
        .join("\n");
    if !imports.is_empty() {
        engine.compile_self_contained_named("<component-registry>", &imports)?;
    }
    Ok(())
}

fn register_file_assets(runtime: &UiRuntimeState, root: &Path) -> Result<(), ScriptViewError> {
    let asset_root = root.join("assets");
    if asset_root.exists() {
        runtime
            .assets
            .register("app", DirectoryAssetProvider::new(&asset_root)?)?;
    }
    Ok(())
}

fn load_file_fonts(directory: &Path) -> Result<Vec<crate::FontSource>, ScriptViewError> {
    if !directory.exists() {
        return Ok(Vec::new());
    }
    let mut paths = collect_font_paths(directory)?;
    paths.retain(|path| {
        path.extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                matches!(
                    extension.to_ascii_lowercase().as_str(),
                    "ttf" | "otf" | "ttc"
                )
            })
    });
    paths.sort();
    paths
        .into_iter()
        .map(|path| {
            let bytes = fs::read(&path).map_err(|error| crate::FontError::Io {
                path: path.display().to_string(),
                message: error.to_string(),
            })?;
            let label = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("font")
                .to_owned();
            crate::FontSource::new(label, bytes).map_err(ScriptViewError::from)
        })
        .collect()
}

fn collect_font_paths(directory: &Path) -> Result<Vec<PathBuf>, ScriptViewError> {
    let mut pending = vec![directory.to_path_buf()];
    let mut files = Vec::new();
    while let Some(current) = pending.pop() {
        for entry in fs::read_dir(&current).map_err(|error| crate::FontError::Io {
            path: current.display().to_string(),
            message: error.to_string(),
        })? {
            let path = entry
                .map_err(|error| crate::FontError::Io {
                    path: current.display().to_string(),
                    message: error.to_string(),
                })?
                .path();
            if path.is_dir() {
                pending.push(path);
            } else {
                files.push(path);
            }
        }
    }
    Ok(files)
}

fn install_declared_fonts(
    fonts: Vec<crate::FontSource>,
    cx: &mut App,
) -> Result<(), ScriptViewError> {
    if fonts.is_empty() {
        return Ok(());
    }
    let fresh = {
        let loaded = &cx.global::<ScriptRuntimeInstallation>().loaded_fonts;
        fonts
            .into_iter()
            .filter(|font| !loaded.contains(&font.fingerprint()))
            .collect::<Vec<_>>()
    };
    if fresh.is_empty() {
        return Ok(());
    }
    let fingerprints = fresh
        .iter()
        .map(crate::FontSource::fingerprint)
        .collect::<Vec<_>>();
    let families = fresh
        .iter()
        .flat_map(crate::FontSource::family_names)
        .collect::<BTreeSet<_>>();
    let bytes = fresh
        .into_iter()
        .map(|font| Cow::Owned(font.into_bytes()))
        .collect();
    cx.text_system()
        .add_fonts(bytes)
        .map_err(|error| crate::FontError::Load(error.to_string()))?;
    let installation = cx.global_mut::<ScriptRuntimeInstallation>();
    installation.loaded_fonts.extend(fingerprints);
    installation.loaded_font_families.extend(families);
    installation.font_names.get_mut().take();
    Ok(())
}

fn preload_component_assets(
    runtime: &UiRuntimeState,
    components: &ComponentRegistry,
) -> Result<(), ScriptViewError> {
    let ids = components
        .iter()
        .flat_map(|(_, component)| component.metadata.assets.iter())
        .map(|asset| {
            let logical = Path::new(asset).with_extension("");
            let logical = logical
                .components()
                .map(|component| component.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            AssetId::parse(format!("app/{logical}")).map_err(ScriptViewError::Asset)
        })
        .collect::<Result<BTreeSet<_>, _>>()?;
    runtime.assets.preload_images(ids)?;
    Ok(())
}

/// The Lucide icons `gpui-rhai add lucide/<name>` installed in `ui/assets/lucide/`,
/// preloaded like a component's assets so `asset("app/lucide/<name>")` draws.
fn preload_lucide_icons(
    runtime: &UiRuntimeState,
    names: impl IntoIterator<Item = String>,
) -> Result<(), ScriptViewError> {
    let ids = names
        .into_iter()
        .map(|name| AssetId::parse(format!("app/lucide/{name}")).map_err(ScriptViewError::Asset))
        .collect::<Result<Vec<_>, _>>()?;
    runtime.assets.preload_images(ids)?;
    Ok(())
}

fn file_lucide_icons(root: &Path) -> Result<Vec<String>, ScriptViewError> {
    let directory = root.join("assets/lucide");
    if !directory.is_dir() {
        return Ok(Vec::new());
    }
    let entries = fs::read_dir(&directory).map_err(|source| ScriptViewError::Io {
        path: directory.clone(),
        source,
    })?;
    let mut names = Vec::new();
    for entry in entries {
        let path = entry
            .map_err(|source| ScriptViewError::Io {
                path: directory.clone(),
                source,
            })?
            .path();
        if path.extension().and_then(|extension| extension.to_str()) == Some("svg")
            && let Some(name) = path.file_stem().and_then(|stem| stem.to_str())
        {
            names.push(name.to_owned());
        }
    }
    names.sort();
    Ok(names)
}

fn validate_manifest_entry(
    manifest: &AppManifest,
    entry: &ModuleId,
) -> Result<(), ScriptViewError> {
    if &manifest.entry == entry {
        Ok(())
    } else {
        Err(ScriptViewError::ManifestEntry {
            manifest: manifest.entry.clone(),
            host: entry.clone(),
        })
    }
}

fn discover_modules(
    root: &Path,
    entry: &Path,
    theme: &Path,
    styles: &Path,
) -> Result<Vec<ModuleId>, ScriptViewError> {
    let mut pending = vec![root.to_path_buf()];
    let mut modules = Vec::new();
    while let Some(directory) = pending.pop() {
        for item in fs::read_dir(&directory).map_err(|source| ScriptViewError::Io {
            path: directory.clone(),
            source,
        })? {
            let item = item.map_err(|source| ScriptViewError::Io {
                path: directory.clone(),
                source,
            })?;
            let path = item.path();
            if path.is_dir() {
                if !matches!(
                    path.file_name().and_then(|name| name.to_str()),
                    Some("locales" | "themes")
                ) {
                    pending.push(path);
                }
            } else if path.extension().and_then(|extension| extension.to_str()) == Some("rhai")
                && path != entry
                && path != theme
                && path != styles
                && path != root.join(TOKEN_BASE_FILE)
                && path != root.join(PROFILE_FILE)
            {
                modules.push(module_id_from_path(root, &path)?);
            }
        }
    }
    modules.sort();
    Ok(modules)
}

fn load_locale_directory(
    engine: &rhai::Engine,
    directory: &Path,
) -> Result<Option<LocaleManager>, ScriptViewError> {
    if !directory.exists() {
        return Ok(None);
    }
    let mut paths = fs::read_dir(directory)
        .map_err(|source| ScriptViewError::Io {
            path: directory.to_path_buf(),
            source,
        })?
        .map(|entry| {
            entry
                .map(|entry| entry.path())
                .map_err(|source| ScriptViewError::Io {
                    path: directory.to_path_buf(),
                    source,
                })
        })
        .collect::<Result<Vec<_>, _>>()?;
    paths.retain(|path| path.extension().and_then(|extension| extension.to_str()) == Some("rhai"));
    paths.sort();
    let mut bundles = Vec::<LocaleBundle>::new();
    for path in paths {
        let source = fs::read_to_string(&path).map_err(|source| ScriptViewError::Io {
            path: path.clone(),
            source,
        })?;
        bundles.push(
            load_locale_source(engine, &path.to_string_lossy(), &source)
                .map_err(|error| ScriptViewError::Locale(error.to_string()))?,
        );
    }
    if bundles.is_empty() {
        return Ok(None);
    }
    let fallback = bundles
        .iter()
        .find(|bundle| bundle.locale == "en")
        .unwrap_or(&bundles[0])
        .locale
        .clone();
    Ok(Some(
        LocaleManager::new(bundles, fallback.clone(), fallback)
            .map_err(|error| ScriptViewError::Locale(error.to_string()))?,
    ))
}

fn load_theme_directory(
    engine: &rhai::Engine,
    directory: &Path,
    primary: &ThemeVariant,
    overrides: &ThemeLayers,
) -> Result<ThemeManager, ScriptViewError> {
    let mut variants = BTreeMap::from([(
        (primary.family.clone(), primary.name.clone()),
        primary.clone(),
    )]);
    if directory.exists() {
        let mut paths = fs::read_dir(directory)
            .map_err(|source| ScriptViewError::Io {
                path: directory.to_path_buf(),
                source,
            })?
            .map(|entry| {
                entry
                    .map(|entry| entry.path())
                    .map_err(|source| ScriptViewError::Io {
                        path: directory.to_path_buf(),
                        source,
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;
        paths.retain(|path| {
            path.extension().and_then(|extension| extension.to_str()) == Some("rhai")
        });
        paths.sort();
        for path in paths {
            let source = fs::read_to_string(&path).map_err(|source| ScriptViewError::Io {
                path: path.clone(),
                source,
            })?;
            let variant =
                load_theme_with_overrides(engine, &path.to_string_lossy(), &source, overrides)?;
            insert_theme_variant(&mut variants, variant)?;
        }
    }
    theme_manager(variants.into_values(), primary)
}

/// A reloaded token base and themes, checked before they become visible.
#[cfg(feature = "dev-reload")]
struct ThemeCandidate {
    /// The new token base, when the application has a token file.
    base: Option<crate::TokenLayer>,
    themes: ThemeManager,
    theme: ThemeVariant,
}

/// The token layers beneath and above every palette theme of one view.
#[derive(Clone, Debug, Default)]
pub(crate) struct ThemeLayers {
    base: Option<crate::TokenLayer>,
    overrides: ThemeTokenOverrides,
}

/// The token base of a file application: the builder source, else
/// `ui/tokens.rhai` when present.
fn file_theme_layers(
    engine: &rhai::Engine,
    entry: &Path,
    builder_source: Option<&str>,
    overrides: &ThemeTokenOverrides,
) -> Result<ThemeLayers, ScriptViewError> {
    let path = entry
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(TOKEN_BASE_FILE);
    let base = match builder_source {
        Some(source) => Some((String::from("<token-base>"), source.to_owned())),
        None if path.exists() => Some((
            path.to_string_lossy().into_owned(),
            fs::read_to_string(&path).map_err(|source| ScriptViewError::Io {
                path: path.clone(),
                source,
            })?,
        )),
        None => None,
    };
    Ok(ThemeLayers {
        base: base
            .map(|(name, source)| {
                crate::load_token_base(engine, &name, &source)
                    .map_err(|error| ScriptViewError::Theme(error.to_string()))
            })
            .transpose()?,
        overrides: overrides.clone(),
    })
}

fn load_file_profile(
    engine: &rhai::Engine,
    ui_root: &Path,
) -> Result<crate::Profile, ScriptViewError> {
    let path = ui_root.join(PROFILE_FILE);
    if !path.exists() {
        return Ok(crate::Profile::default());
    }
    let source = fs::read_to_string(&path).map_err(|source| ScriptViewError::Io {
        path: path.clone(),
        source,
    })?;
    crate::load_profile_source(engine, &path.to_string_lossy(), &source)
        .map_err(ScriptViewError::Extension)
}

fn embedded_theme_layers(
    engine: &rhai::Engine,
    token_base: Option<&str>,
    overrides: &ThemeTokenOverrides,
) -> Result<ThemeLayers, ScriptViewError> {
    Ok(ThemeLayers {
        base: token_base
            .map(|source| {
                crate::load_token_base(engine, "<embedded-tokens>", source)
                    .map_err(|error| ScriptViewError::Theme(error.to_string()))
            })
            .transpose()?,
        overrides: overrides.clone(),
    })
}

/// File name of the token base inside the UI root.
pub(crate) const TOKEN_BASE_FILE: &str = "tokens.rhai";
/// File name of the profile configuration inside the UI root.
pub(crate) const PROFILE_FILE: &str = "profile.rhai";

fn load_theme_with_overrides(
    engine: &rhai::Engine,
    source_name: &str,
    source: &str,
    layers: &ThemeLayers,
) -> Result<ThemeVariant, ScriptViewError> {
    crate::load_theme_with_layers(
        engine,
        layers.base.as_ref(),
        source_name,
        source,
        &layers.overrides,
    )
    .map_err(|error| ScriptViewError::Theme(error.to_string()))
}

fn validated_themes(
    themes: ThemeManager,
    exports: &crate::ComponentRegistry,
) -> Result<ThemeManager, ScriptViewError> {
    validate_component_tokens(&themes, exports)?;
    Ok(themes)
}

/// Check every loaded theme against the tokens declared by components.
fn validate_component_tokens(
    themes: &ThemeManager,
    exports: &crate::ComponentRegistry,
) -> Result<(), ScriptViewError> {
    for variant in themes.variants() {
        for (_, definition) in exports.iter() {
            let metadata = &definition.metadata;
            let environment = metadata
                .environment
                .iter()
                .map(|name| format!("environment.{name}"))
                .collect::<Vec<_>>();
            variant
                .require(
                    metadata.id.as_str(),
                    metadata
                        .tokens
                        .iter()
                        .chain(&environment)
                        .map(String::as_str),
                )
                .map_err(|error| ScriptViewError::Theme(error.to_string()))?;
        }
    }
    Ok(())
}

fn insert_theme_variant(
    variants: &mut BTreeMap<(String, String), ThemeVariant>,
    variant: ThemeVariant,
) -> Result<(), ScriptViewError> {
    let key = (variant.family.clone(), variant.name.clone());
    if let Some(existing) = variants.get(&key) {
        if existing == &variant {
            return Ok(());
        }
        return Err(ScriptViewError::Theme(format!(
            "theme `{}/{}` is defined more than once with different tokens",
            key.0, key.1
        )));
    }
    variants.insert(key, variant);
    Ok(())
}

fn theme_manager(
    variants: impl IntoIterator<Item = ThemeVariant>,
    primary: &ThemeVariant,
) -> Result<ThemeManager, ScriptViewError> {
    ThemeManager::from_variants(
        variants,
        ThemeSelection::new(primary.family.clone(), primary.name.clone()),
    )
    .map_err(|error| ScriptViewError::Theme(error.to_string()))
}

#[derive(Clone)]
struct WindowProgram {
    compiled: CompiledUi,
    state_schema: ComponentStateSchema,
    component_exports: ComponentRegistry,
    component_renderers: BTreeMap<ModuleId, crate::engine::RegisteredComponentRender>,
}

struct ScriptWindowFactory {
    program: RefCell<WindowProgram>,
    runtime: Rc<RefCell<UiRuntimeState>>,
    extensions: Rc<Vec<Box<dyn ScriptViewExtension>>>,
    theme: ThemeVariant,
    #[cfg(feature = "dev-reload")]
    theme_layers: RefCell<ThemeLayers>,
    show_error_banner: Cell<bool>,
    /// The mounting view's reporting, which the script windows it opens share.
    error_reporting: RefCell<ErrorReporting>,
    /// The mounting view's [`ScriptViewConfig::render_islands`].
    render_islands: Cell<Option<bool>>,
    /// The mounting view's [`ScriptViewConfig::focus_indicators`].
    focus_indicators: Cell<FocusIndicators>,
    execution_policy: ScriptExecutionPolicy,
    /// [`ScriptView::accept_file_drops`], for every view the factory mounts.
    accept_file_drops: bool,
    #[cfg(feature = "dev-reload")]
    development: bool,
}

impl ScriptWindowFactory {
    fn instantiate(
        &self,
        view_id: &str,
        window_id: &str,
        mount_lease: Option<&std::rc::Weak<()>>,
    ) -> Result<(RuntimeEngine, ScriptLifecycle, PrimitiveRegistry), ScriptViewError> {
        let mut engine = RuntimeEngine::new();
        self.execution_policy.apply(&mut engine);
        configure_extension_engine(&self.extensions, &mut engine)
            .map_err(ScriptViewError::Extension)?;
        let program = self.program.borrow().clone();
        engine.restore_component_exports(program.component_exports.clone())?;
        engine.restore_component_renderers(program.component_renderers.clone())?;
        let lifecycle = self.mount_lifecycle(
            &mut engine,
            program,
            view_id,
            window_id,
            WindowCommandPolicy::ApplicationOwned,
            false,
            mount_lease,
        )?;
        let primitives = engine.primitive_registry();
        primitives.set_file_drops(
            self.accept_file_drops
                .then(|| self.runtime.borrow().dropped_files.clone()),
        );
        Ok((engine, lifecycle, primitives))
    }

    #[allow(clippy::too_many_arguments)]
    fn mount_lifecycle(
        &self,
        engine: &mut RuntimeEngine,
        program: WindowProgram,
        view_id: &str,
        window_id: &str,
        policy: WindowCommandPolicy,
        register_window: bool,
        mount_lease: Option<&std::rc::Weak<()>>,
    ) -> Result<ScriptLifecycle, ScriptViewError> {
        {
            let mut runtime = self.runtime.borrow_mut();
            if register_window {
                runtime
                    .windows
                    .register_open_for_view(window_id, policy, view_id)
                    .map_err(|error| ScriptViewError::Extension(error.to_string()))?;
            }
            if let Some(lease) = mount_lease {
                runtime
                    .windows
                    .qualify_mount(window_id, lease)
                    .map_err(|error| ScriptViewError::Extension(error.to_string()))?;
            }
            for extension in self.extensions.iter() {
                extension
                    .configure_window(window_id, &mut runtime)
                    .map_err(ScriptViewError::Extension)?;
            }
        }
        let mut lifecycle = ScriptLifecycle::new(
            program.compiled,
            Rc::clone(&self.runtime),
            ComponentInstancePath::root("View", view_id),
            Some(window_id.to_owned()),
            BTreeMap::new(),
            &program.state_schema,
        )?
        .with_view_id(view_id);
        if let Err(error) = lifecycle.start(engine) {
            let message = error.to_string();
            if let crate::LifecycleError::Runtime(runtime_error) = &error
                && let Ok(context) = lifecycle.diagnostic_context(engine, None)
            {
                return Err(ScriptViewError::ScriptDiagnostic {
                    message,
                    diagnostic: Box::new(Diagnostic::from_runtime(runtime_error, &context)),
                });
            }
            return Err(ScriptViewError::Lifecycle(error));
        }
        Ok(lifecycle)
    }

    #[cfg(feature = "dev-reload")]
    fn update_program(
        &self,
        compiled: CompiledUi,
        state_schema: ComponentStateSchema,
        component_exports: ComponentRegistry,
        component_renderers: BTreeMap<ModuleId, crate::engine::RegisteredComponentRender>,
    ) {
        *self.program.borrow_mut() = WindowProgram {
            compiled,
            state_schema,
            component_exports,
            component_renderers,
        };
    }

    fn program(&self) -> WindowProgram {
        self.program.borrow().clone()
    }
}

#[derive(Default)]
struct NativeWindowRegistry {
    handles: BTreeMap<String, NativeWindowRegistration>,
    force_close: std::collections::BTreeSet<String>,
}

#[derive(Clone)]
struct NativeWindowRegistration {
    handle: AnyWindowHandle,
    authority: NativeWindowAuthority,
}

fn window_command_is_current(
    command: &crate::QueuedWindowCommand,
    windows: &crate::WindowCommandRegistry,
    cx: &App,
) -> bool {
    windows.is_current_target(command)
        && windows.is_current_origin(command)
        && (command.is_host_origin()
            || command.source_binding().is_some_and(|binding| {
                NativeWindowAuthority {
                    window: binding.window,
                    lease: binding.lease,
                }
                .is_current(cx)
            }))
}

/// The runtime clock a mounted view uses unless its Host sets one: GPUI's
/// executor clock, which is the system clock in an application and the test
/// scheduler's in a test, where `advance_clock` moves timers and motion along
/// with GPUI's own timers instead of waiting on real time.
struct ExecutorRuntimeClock(gpui::BackgroundExecutor);

impl crate::RuntimeClockSource for ExecutorRuntimeClock {
    fn now(&self) -> Instant {
        self.0.now()
    }
}

pub struct PreparedScriptView {
    engine: RuntimeEngine,
    theme: ThemeVariant,
    entry: PathBuf,
    ui_root: PathBuf,
    theme_path: PathBuf,
    style_path: PathBuf,
    development: bool,
    factory: Rc<ScriptWindowFactory>,
    /// The Host set no runtime clock: mounting installs GPUI's.
    executor_clock: bool,
    key_bindings: Vec<KeyBindingSpec>,
    fonts: Vec<crate::FontSource>,
    #[cfg(feature = "dev-reload")]
    module_cache: ModuleCompileCache,
}

impl PreparedScriptView {
    #[must_use]
    pub fn key_bindings(&self) -> &[KeyBindingSpec] {
        &self.key_bindings
    }

    /// Mount one isolated script view into an existing GPUI window.
    ///
    /// # Errors
    ///
    /// Returns identity, lifecycle, extension, or watcher errors.
    pub fn mount(
        self,
        config: ScriptViewConfig,
        host: ScriptViewHost,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<ScriptViewHandle, ScriptViewError> {
        self.mount_with_registry(
            config,
            host,
            &Rc::new(RefCell::new(NativeWindowRegistry::default())),
            WindowCommandPolicy::Disabled,
            window,
            cx,
        )
    }

    /// Mount the single script command owner of an existing Rust-owned window.
    ///
    /// Unlike [`Self::mount`], this explicitly enables open/focus/close commands,
    /// registers the native window, and installs the script close interceptor.
    /// Rust still owns the window's root and layout. Other views on the same
    /// Host use ordinary `mount` and do not inherit this authority. This replaces
    /// the window's previous should-close callback; opt in only when delegating
    /// that policy to this view. Disposing the view does not close the window.
    ///
    /// # Errors
    ///
    /// Returns mount errors, [`ScriptViewError::WindowCommandOwner`] for an
    /// existing command owner, or [`ScriptViewError::WrongNativeWindow`] when
    /// the Host belongs to another native window.
    pub fn mount_window(
        self,
        config: ScriptViewConfig,
        host: ScriptViewHost,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<ScriptViewHandle, ScriptViewError> {
        self.mount_with_registry(
            config,
            host,
            &Rc::new(RefCell::new(NativeWindowRegistry::default())),
            WindowCommandPolicy::ApplicationOwned,
            window,
            cx,
        )
    }

    #[allow(clippy::too_many_lines)]
    fn mount_with_registry(
        mut self,
        config: ScriptViewConfig,
        host: ScriptViewHost,
        native_windows: &Rc<RefCell<NativeWindowRegistry>>,
        policy: WindowCommandPolicy,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<ScriptViewHandle, ScriptViewError> {
        install(cx);
        install_declared_fonts(std::mem::take(&mut self.fonts), cx)?;
        #[cfg(feature = "dev-reload")]
        let watcher = development_watcher(self.development, &self.ui_root)?;
        let mount_lease = host.reserve_view(&config.view_id)?;
        self.factory
            .error_reporting
            .replace(config.error_reporting.clone());
        self.factory.render_islands.set(config.render_islands);
        self.factory.focus_indicators.set(config.focus_indicators);
        let window_authority = host
            .bind_window(&config.view_id, window.window_handle(), policy, cx)
            .inspect_err(|_| {
                host.unregister_view(&config.view_id, &mount_lease);
            })?;
        let window_id = host.window_id();
        if self.executor_clock {
            self.factory.runtime.borrow_mut().clock = crate::RuntimeClock::from_source(
                ExecutorRuntimeClock(cx.background_executor().clone()),
            );
        }
        self.factory
            .runtime
            .borrow_mut()
            .update_window_appearance(&window_id, system_appearance(window.appearance()));
        let lifecycle = mount_prepared_lifecycle(
            &self.factory,
            &mut self.engine,
            &host,
            &config.view_id,
            &window_id,
            policy,
            &mount_lease,
        )?;
        if window_authority.is_some() {
            self.factory
                .runtime
                .borrow_mut()
                .windows
                .bind_native(&window_id, window.window_handle().window_id())
                .map_err(|error| ScriptViewError::Extension(error.to_string()))?;
        }
        #[cfg(not(feature = "dev-reload"))]
        let _ = (
            &self.entry,
            &self.ui_root,
            &self.theme_path,
            &self.style_path,
            self.development,
        );
        let primitives = self.engine.primitive_registry();
        primitives.set_file_drops(
            self.factory
                .accept_file_drops
                .then(|| self.factory.runtime.borrow().dropped_files.clone()),
        );
        let timings = self.engine.take_timings();
        let factory = Rc::clone(&self.factory);
        let overlays = host.overlays();
        let view_id = config.view_id.clone();
        let view_host = host.clone();
        let (theme_handle, view_theme_handle) =
            theme_handles_for_lifecycle(&lifecycle, &self.theme, window, cx);
        let view_state = Rc::new(Cell::new(ScriptViewState::Active));
        let entity_view_state = Rc::clone(&view_state);
        let entity_activity_wake = crate::async_runtime::AsyncWake::default();
        let entity = cx.new(|entity_cx| {
            let runtime_tasks = spawn_host_runtime_tasks(
                entity_cx,
                &lifecycle,
                Rc::clone(&entity_view_state),
                entity_activity_wake.clone(),
            );
            let host_focus = entity_cx.focus_handle();
            #[cfg(feature = "dev-reload")]
            let reload_task = watcher
                .as_ref()
                .map(|_| spawn_host_reload_poll(entity_cx, Rc::clone(&entity_view_state)));
            ScriptHostView {
                mount_lease: mount_lease.clone(),
                view_id: view_id.clone(),
                window_id,
                engine: self.engine,
                lifecycle,
                primitives,
                last_failure: None,
                failure_serial: 0,
                reported_failure_serial: 0,
                presentation_diagnostics:
                    crate::presentation_diagnostic::PresentationDiagnostics::default(),
                theme: self.theme,
                theme_handle: view_theme_handle,
                #[cfg(feature = "dev-reload")]
                development: self.development,
                #[cfg(feature = "dev-reload")]
                inspector_open: false,
                timings,
                render_statistics: ScriptViewRenderStatistics::default(),
                derived_key: None,
                islands: IslandTable::new(config.render_islands, config.root_width),
                frame: None,
                overlays,
                host: view_host,
                paint_background: config.paint_background,
                show_error_banner: config.show_error_banner,
                error_reporting: config.error_reporting.clone(),
                window_drag_areas: config.window_drag_areas,
                focus_indicators: config.focus_indicators,
                navigating: false,
                content_bounds: None,
                factory,
                native_windows: Rc::clone(native_windows),
                host_focus,
                focus_handles: BTreeMap::new(),
                page_focus: BTreeMap::new(),
                page_scopes: BTreeMap::new(),
                navigation_focus_epoch: 0,
                visible_pages: BTreeSet::new(),
                focus_within_listeners: BTreeMap::new(),
                scroll_handles: BTreeMap::new(),
                scroll_anchors: BTreeMap::new(),
                text_selection: crate::renderer::TextSelectionRegistry::default(),
                last_motion_sample: None,
                motion_waits_for_clock: false,
                state: entity_view_state,
                direct_signal_access: Rc::new(Cell::new(false)),
                pending_interaction_cancels: BTreeSet::new(),
                activity_wake: entity_activity_wake,
                _runtime_tasks: runtime_tasks,
                window_activation: None,
                window_appearance: None,
                window_closed: None,
                #[cfg(feature = "dev-reload")]
                module_cache: self.module_cache,
                #[cfg(feature = "dev-reload")]
                watcher,
                #[cfg(feature = "dev-reload")]
                entry: self.entry,
                #[cfg(feature = "dev-reload")]
                ui_root: self.ui_root,
                #[cfg(feature = "dev-reload")]
                theme_path: self.theme_path,
                #[cfg(feature = "dev-reload")]
                style_path: self.style_path,
                #[cfg(feature = "dev-reload")]
                _reload_task: reload_task,
                #[cfg(feature = "dev-reload")]
                pending_reload_paths: BTreeSet::new(),
                #[cfg(feature = "dev-reload")]
                failed_reload_paths: BTreeSet::new(),
            }
        });
        install_window_lifecycle_hooks(&entity, window, cx);
        if let Some(authority) = window_authority {
            native_windows.borrow_mut().handles.insert(
                host.window_id(),
                NativeWindowRegistration {
                    handle: window.window_handle(),
                    authority,
                },
            );
            install_close_interceptor(window, cx, &entity);
        }
        attach_script_view_focus(&host, &config.view_id, &entity, cx);
        Ok(mounted_script_view_handle(
            entity,
            theme_handle,
            host,
            config,
            view_state,
            mount_lease,
        ))
    }
}

#[cfg(feature = "dev-reload")]
fn development_watcher(
    development: bool,
    ui_root: &Path,
) -> Result<Option<FileWatcher>, ScriptViewError> {
    if development && !ui_root.as_os_str().is_empty() {
        Ok(Some(FileWatcher::new(ui_root)?))
    } else {
        Ok(None)
    }
}

type WindowOptionsConfigurator =
    Box<dyn FnOnce(WindowOptions, &mut App) -> WindowOptions + 'static>;

pub struct ScriptApplication {
    prepared: PreparedScriptView,
    window_size: (f32, f32),
    window_options: Option<WindowOptionsConfigurator>,
    show_error_banner: bool,
    mirror_errors_to_stderr: bool,
    window_drag_areas: bool,
    app_identity: Option<(String, String)>,
}

impl ScriptApplication {
    #[must_use]
    pub const fn new(prepared: PreparedScriptView) -> Self {
        Self {
            prepared,
            window_size: (720.0, 480.0),
            window_options: None,
            show_error_banner: true,
            mirror_errors_to_stderr: true,
            window_drag_areas: false,
            app_identity: None,
        }
    }

    #[must_use]
    pub const fn window_size(mut self, width: f32, height: f32) -> Self {
        self.window_size = (width, height);
        self
    }

    /// Control built-in runtime-error banners in standalone script windows.
    ///
    /// Applications that disable them must provide another visible surface for
    /// [`ScriptViewHandle::last_error`].
    #[must_use]
    pub const fn show_error_banner(mut self, show: bool) -> Self {
        self.show_error_banner = show;
        self
    }

    /// Print each new failure of a script window to stderr, so an unattended
    /// run fails loudly. On by default; see
    /// [`ScriptViewConfig::mirror_errors_to_stderr`].
    #[must_use]
    pub const fn mirror_errors_to_stderr(mut self, mirror: bool) -> Self {
        self.mirror_errors_to_stderr = mirror;
        self
    }

    /// Let `window_drag_area()` nodes in the main window's view move the window,
    /// for an application that hides the platform title bar through
    /// [`Self::window_options`] and draws its own (`TitleBar` with
    /// `window_drag`). See [`ScriptViewConfig::window_drag_areas`].
    #[must_use]
    pub const fn window_drag_areas(mut self, enabled: bool) -> Self {
        self.window_drag_areas = enabled;
        self
    }

    /// Configure the trusted standalone window without exposing native window
    /// authority to Rhai. The callback receives the centered default options.
    #[must_use]
    pub fn window_options(
        mut self,
        configure: impl FnOnce(WindowOptions, &mut App) -> WindowOptions + 'static,
    ) -> Self {
        self.window_options = Some(Box::new(configure));
        self
    }

    /// The application's identifier (reverse DNS, `com.example.app`) and
    /// name, which Linux and Windows show on system notifications. macOS takes
    /// both from the bundle's `Info.plist` instead (see [`crate::system`]).
    #[must_use]
    pub fn app_identity(mut self, identifier: impl Into<String>, name: impl Into<String>) -> Self {
        self.app_identity = Some((identifier.into(), name.into()));
        self
    }

    /// Run this prepared view as a standalone GPUI application.
    ///
    /// # Errors
    ///
    /// Returns key-binding, mount, or native-window errors.
    pub fn run(self) -> Result<(), ScriptViewError> {
        let error = Rc::new(RefCell::new(None));
        let reported_error = Rc::clone(&error);
        let native_windows = Rc::new(RefCell::new(NativeWindowRegistry::default()));
        let window_size = self.window_size;
        let window_options = self.window_options;
        let prepared = self.prepared;
        let show_error_banner = self.show_error_banner;
        let mirror_errors_to_stderr = self.mirror_errors_to_stderr;
        let window_drag_areas = self.window_drag_areas;
        let app_identity = self.app_identity;
        prepared.factory.show_error_banner.set(show_error_banner);
        gpui_platform::application().run(move |cx: &mut App| {
            install(cx);
            if let Some((identifier, name)) = &app_identity {
                cx.set_app_identity(identifier, name);
            }
            let host = match ScriptViewHost::new("main", cx) {
                Ok(host) => host,
                Err(error) => {
                    report_fatal(&reported_error, error.to_string());
                    cx.quit();
                    return;
                }
            };
            if let Err(error) = host.bind_keys(prepared.key_bindings.clone(), cx) {
                report_fatal(&reported_error, error.to_string());
                cx.quit();
                return;
            }
            #[cfg(feature = "dev-reload")]
            cx.bind_keys([
                KeyBinding::new("cmd-alt-i", ToggleInspector, Some(HOST_KEY_CONTEXT)),
                KeyBinding::new("f12", ToggleInspector, Some(HOST_KEY_CONTEXT)),
            ]);
            let window_options = standalone_window_options(window_size, window_options, cx);
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
            let view_native_windows = Rc::clone(&native_windows);
            let mount_error = Rc::clone(&reported_error);
            let result = cx.open_window(window_options, move |window, cx| {
                let root = cx.new(|_| ScriptApplicationRoot {
                    host: host.clone(),
                    view: None,
                    error: None,
                });
                let weak_root = root.downgrade();
                window.defer(cx, move |window, cx| {
                    let view = prepared.mount_with_registry(
                        ScriptViewConfig::new("main")
                            .fills_window()
                            .paint_background(true)
                            .show_error_banner(show_error_banner)
                            .mirror_errors_to_stderr(mirror_errors_to_stderr)
                            .window_drag_areas(window_drag_areas),
                        host,
                        &view_native_windows,
                        WindowCommandPolicy::ApplicationOwned,
                        window,
                        cx,
                    );
                    match view {
                        Ok(view) => {
                            let _ = view.focus(window, cx);
                            let _ = weak_root.update(cx, |root, cx| {
                                root.view = Some(view);
                                cx.notify();
                            });
                        }
                        Err(error) => {
                            let message = error.to_string();
                            report_fatal(&mount_error, message.clone());
                            let _ = weak_root.update(cx, |root, cx| {
                                root.error = Some(message);
                                cx.notify();
                            });
                            cx.defer(|cx| cx.quit());
                        }
                    }
                });
                root
            });
            match result {
                Ok(_handle) => {
                    cx.activate(true);
                }
                Err(error) => {
                    report_fatal(&reported_error, error.to_string());
                    cx.quit();
                }
            }
        });
        match error.borrow_mut().take() {
            Some(message) => Err(ScriptViewError::Window(message)),
            None => Ok(()),
        }
    }
}

/// Record a fatal startup error. Platforms such as macOS terminate the process
/// on quit, so `run` may never return it; the message is also written to stderr.
fn report_fatal(slot: &RefCell<Option<String>>, message: String) {
    eprintln!("gpui-rhai: {message}");
    *slot.borrow_mut() = Some(message);
}

fn standalone_window_options(
    window_size: (f32, f32),
    configure: Option<WindowOptionsConfigurator>,
    cx: &mut App,
) -> WindowOptions {
    let bounds = Bounds::centered(None, size(px(window_size.0), px(window_size.1)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        ..WindowOptions::default()
    };
    match configure {
        Some(configure) => configure(options, cx),
        None => options,
    }
}

struct ScriptApplicationRoot {
    host: ScriptViewHost,
    view: Option<ScriptViewHandle>,
    error: Option<String>,
}

impl Render for ScriptApplicationRoot {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        self.host.container(self.view.as_ref().map_or_else(
            || {
                self.error.as_ref().map_or_else(
                    || div().child("Loading…").into_any_element(),
                    |error| div().child(error.clone()).into_any_element(),
                )
            },
            |view| {
                view.element()
                    .unwrap_or_else(|error| div().child(error.to_string()).into_any_element())
            },
        ))
    }
}

#[allow(clippy::too_many_lines)]
fn open_secondary_window(
    spec: &ScriptWindowSpec,
    factory: &Rc<ScriptWindowFactory>,
    native_windows: &Rc<RefCell<NativeWindowRegistry>>,
    cx: &mut App,
) -> Result<(), ScriptFailure> {
    let factory = Rc::clone(factory);
    let native_windows = Rc::clone(native_windows);
    let window_id = spec.id.clone();
    let host = ScriptViewHost::new(window_id.clone(), cx).map_err(ScriptFailure::from)?;
    let mount_lease = host.reserve_view(&window_id).map_err(ScriptFailure::from)?;
    factory
        .runtime
        .borrow_mut()
        .windows
        .qualify_mount(&window_id, &mount_lease)
        .map_err(|error| ScriptFailure::plain(error.to_string()))?;
    let startup_error = Rc::new(RefCell::new(None));
    let view_startup_error = Rc::clone(&startup_error);
    let options = script_window_options(spec, cx);
    let view_factory = Rc::clone(&factory);
    let view_native_windows = Rc::clone(&native_windows);
    let view_window_id = window_id.clone();
    let view_host = host.clone();
    let view_mount_lease = mount_lease.clone();
    let result = cx.open_window(options, move |window, cx| {
        let window_authority = view_host
            .bind_window(
                &view_window_id,
                window.window_handle(),
                WindowCommandPolicy::ApplicationOwned,
                cx,
            )
            .expect("fresh secondary Host has no native window or command owner");
        view_factory
            .runtime
            .borrow_mut()
            .windows
            .bind_native(&view_window_id, window.window_handle().window_id())
            .expect("secondary reservation keeps its qualified mount identity");
        view_factory
            .runtime
            .borrow_mut()
            .update_window_appearance(&view_window_id, system_appearance(window.appearance()));
        // Init/effects run only after the native appearance and the same
        // reserved mount are known. Never replay side-effecting init to repair
        // a guessed pre-native theme.
        let (engine, lifecycle, primitives) = match view_factory.instantiate(
            &view_window_id,
            &view_window_id,
            Some(&view_mount_lease),
        ) {
            Ok(instance) => instance,
            Err(error) => {
                view_host.unregister_view(&view_window_id, &view_mount_lease);
                let root = ComponentInstancePath::root("View", &view_window_id);
                let _ = view_factory
                    .runtime
                    .borrow_mut()
                    .release_window(&view_window_id, &root);
                let failure = ScriptFailure::from(error);
                let message = failure.message.clone();
                *view_startup_error.borrow_mut() = Some(failure);
                return cx.new(|_| ScriptApplicationRoot {
                    host: view_host,
                    view: None,
                    error: Some(message),
                });
            }
        };
        let timings = engine.take_timings();
        let (theme_handle, view_theme_handle) =
            theme_handles_for_lifecycle(&lifecycle, &view_factory.theme, window, cx);
        let view_state = Rc::new(Cell::new(ScriptViewState::Active));
        let entity_view_state = Rc::clone(&view_state);
        let entity_activity_wake = crate::async_runtime::AsyncWake::default();
        let entity = cx.new(|entity_cx| {
            let runtime_tasks = spawn_host_runtime_tasks(
                entity_cx,
                &lifecycle,
                Rc::clone(&entity_view_state),
                entity_activity_wake.clone(),
            );
            let host_focus = entity_cx.focus_handle();
            ScriptHostView {
                mount_lease: view_mount_lease.clone(),
                view_id: view_window_id.clone(),
                window_id: view_window_id.clone(),
                engine,
                lifecycle,
                primitives,
                last_failure: None,
                failure_serial: 0,
                reported_failure_serial: 0,
                presentation_diagnostics:
                    crate::presentation_diagnostic::PresentationDiagnostics::default(),
                theme: view_factory.theme.clone(),
                theme_handle: view_theme_handle,
                #[cfg(feature = "dev-reload")]
                development: view_factory.development,
                #[cfg(feature = "dev-reload")]
                inspector_open: false,
                timings,
                render_statistics: ScriptViewRenderStatistics::default(),
                derived_key: None,
                islands: IslandTable::new(view_factory.render_islands.get(), RootWidth::Window),
                frame: None,
                overlays: view_host.overlays(),
                host: view_host.clone(),
                paint_background: true,
                show_error_banner: view_factory.show_error_banner.get(),
                error_reporting: view_factory.error_reporting.borrow().clone(),
                window_drag_areas: false,
                focus_indicators: view_factory.focus_indicators.get(),
                navigating: false,
                content_bounds: None,
                factory: Rc::clone(&view_factory),
                native_windows: Rc::clone(&view_native_windows),
                host_focus,
                focus_handles: BTreeMap::new(),
                page_focus: BTreeMap::new(),
                page_scopes: BTreeMap::new(),
                navigation_focus_epoch: 0,
                visible_pages: BTreeSet::new(),
                focus_within_listeners: BTreeMap::new(),
                scroll_handles: BTreeMap::new(),
                scroll_anchors: BTreeMap::new(),
                text_selection: crate::renderer::TextSelectionRegistry::default(),
                last_motion_sample: None,
                motion_waits_for_clock: false,
                state: entity_view_state,
                direct_signal_access: Rc::new(Cell::new(false)),
                pending_interaction_cancels: BTreeSet::new(),
                activity_wake: entity_activity_wake,
                _runtime_tasks: runtime_tasks,
                window_activation: None,
                window_appearance: None,
                window_closed: None,
                #[cfg(feature = "dev-reload")]
                module_cache: ModuleCompileCache::new(),
                #[cfg(feature = "dev-reload")]
                watcher: None,
                #[cfg(feature = "dev-reload")]
                entry: PathBuf::new(),
                #[cfg(feature = "dev-reload")]
                ui_root: PathBuf::new(),
                #[cfg(feature = "dev-reload")]
                theme_path: PathBuf::new(),
                #[cfg(feature = "dev-reload")]
                style_path: PathBuf::new(),
                #[cfg(feature = "dev-reload")]
                _reload_task: None,
                #[cfg(feature = "dev-reload")]
                pending_reload_paths: BTreeSet::new(),
                #[cfg(feature = "dev-reload")]
                failed_reload_paths: BTreeSet::new(),
            }
        });
        install_window_lifecycle_hooks(&entity, window, cx);
        if let Some(authority) = window_authority {
            view_native_windows.borrow_mut().handles.insert(
                view_window_id.clone(),
                NativeWindowRegistration {
                    handle: window.window_handle(),
                    authority,
                },
            );
        }
        view_host.attach_view_focus(&view_window_id, entity.read(cx).host_focus.clone());
        let view = ScriptViewHandle(Rc::new(ScriptViewHandleInner {
            entity: entity.clone(),
            theme: theme_handle,
            host: view_host.clone(),
            view_id: view_window_id,
            state: view_state,
            measured_bounds: Rc::new(Cell::new(None)),
            mount_lease: view_mount_lease,
        }));
        let _ = view.focus(window, cx);
        install_close_interceptor(window, cx, &entity);
        cx.new(|_| ScriptApplicationRoot {
            host: view_host,
            view: Some(view),
            error: None,
        })
    });
    match result {
        Ok(handle) => {
            if let Some(error) = startup_error.borrow_mut().take() {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
                return Err(error);
            }
            factory
                .runtime
                .borrow_mut()
                .windows
                .mark_open(&window_id)
                .map_err(|error| ScriptFailure::plain(error.to_string()))?;
            Ok(())
        }
        Err(error) => {
            host.unregister_view(&window_id, &mount_lease);
            let root = ComponentInstancePath::root("View", &window_id);
            let mut runtime = factory.runtime.borrow_mut();
            let _ = runtime.release_window(&window_id, &root);
            Err(ScriptFailure::plain(error.to_string()))
        }
    }
}

fn script_window_options(spec: &ScriptWindowSpec, cx: &mut App) -> WindowOptions {
    let bounds = Bounds::centered(
        None,
        size(
            px(validated_dimension_to_f32(spec.width)),
            px(validated_dimension_to_f32(spec.height)),
        ),
        cx,
    );
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some(SharedString::from(spec.title.clone())),
            ..TitlebarOptions::default()
        }),
        focus: spec.focus,
        ..WindowOptions::default()
    }
}

fn install_close_interceptor(window: &Window, cx: &App, entity: &gpui::Entity<ScriptHostView>) {
    let weak = entity.downgrade();
    window.on_window_should_close(cx, move |_, app| {
        weak.update(app, ScriptHostView::should_close)
            .unwrap_or(true)
    });
}

struct HostRuntimeTasks {
    _frame_poll: Task<()>,
    _task_delivery: Task<()>,
    _subscription_delivery: Task<()>,
    _virtual_delivery: Task<()>,
}

fn spawn_host_runtime_tasks(
    cx: &mut Context<ScriptHostView>,
    lifecycle: &ScriptLifecycle,
    state: Rc<Cell<ScriptViewState>>,
    activity_wake: crate::async_runtime::AsyncWake,
) -> HostRuntimeTasks {
    let (task_wake, subscription_wake, virtual_wake) = {
        let runtime = lifecycle.runtime();
        let runtime = runtime.borrow();
        (
            runtime.tasks.wake(),
            runtime.subscriptions.wake(),
            runtime.virtual_requests.wake(),
        )
    };
    HostRuntimeTasks {
        _frame_poll: spawn_host_frame_poll(cx, state, activity_wake),
        _task_delivery: spawn_host_delivery_pump(cx, task_wake),
        _subscription_delivery: spawn_host_delivery_pump(cx, subscription_wake),
        _virtual_delivery: spawn_host_delivery_pump(cx, virtual_wake),
    }
}

fn spawn_host_frame_poll(
    cx: &mut Context<ScriptHostView>,
    state: Rc<Cell<ScriptViewState>>,
    activity_wake: crate::async_runtime::AsyncWake,
) -> Task<()> {
    let mut listener = activity_wake.listen();
    cx.spawn(async move |entity: gpui::WeakEntity<ScriptHostView>, cx| {
        loop {
            match state.get() {
                ScriptViewState::Disposed => break,
                ScriptViewState::Suspended => {
                    listener.await;
                    listener = activity_wake.listen();
                    continue;
                }
                ScriptViewState::Active => {}
            }
            cx.background_executor()
                .timer(Duration::from_millis(16))
                .await;
            if entity.update(cx, ScriptHostView::poll_async).is_err() {
                break;
            }
        }
    })
}

fn spawn_host_delivery_pump(
    cx: &mut Context<ScriptHostView>,
    wake: crate::async_runtime::AsyncWake,
) -> Task<()> {
    // Register before the entity becomes externally visible. The first drain
    // catches work that completed during lifecycle initialization; thereafter
    // the listener closes the send/drain race without fixed-rate polling.
    let mut listener = wake.listen();
    cx.spawn(async move |entity: gpui::WeakEntity<ScriptHostView>, cx| {
        loop {
            if entity.update(cx, ScriptHostView::poll_async).is_err() {
                break;
            }
            listener.await;
            listener = wake.listen();
        }
    })
}

#[cfg(feature = "dev-reload")]
fn spawn_host_reload_poll(
    cx: &mut Context<ScriptHostView>,
    state: Rc<Cell<ScriptViewState>>,
) -> Task<()> {
    cx.spawn(async move |entity: gpui::WeakEntity<ScriptHostView>, cx| {
        loop {
            if state.get() == ScriptViewState::Disposed {
                break;
            }
            cx.background_executor()
                .timer(Duration::from_millis(100))
                .await;
            if entity.update(cx, ScriptHostView::poll_reload).is_err() {
                break;
            }
        }
    })
}

#[allow(clippy::cast_possible_truncation)]
fn validated_dimension_to_f32(value: f64) -> f32 {
    debug_assert!(value.is_finite() && (200.0..=4096.0).contains(&value));
    value as f32
}

fn pixel_from_f64(value: f64) -> Pixels {
    px(value.to_string().parse::<f32>().unwrap_or(f32::MAX))
}

fn event_response_from_dynamic(value: &rhai::Dynamic) -> crate::EventResponse {
    if value.is::<crate::EventResponse>() {
        value.clone_cast::<crate::EventResponse>()
    } else if value.is::<rhai::ImmutableString>()
        && value.clone_cast::<rhai::ImmutableString>().as_str() == "propagate"
    {
        crate::EventResponse::new()
    } else {
        crate::EventResponse::new().stop()
    }
}

fn automation_pointer_id(payload: &UiValue) -> Option<u64> {
    let UiValue::Map(payload) = payload else {
        return None;
    };
    match payload.get("pointer_id") {
        Some(UiValue::Integer(id)) => u64::try_from(*id).ok(),
        _ => None,
    }
}

#[derive(Clone, Debug)]
struct ScriptFailure {
    message: String,
    diagnostic: Option<Box<Diagnostic>>,
}

impl ScriptFailure {
    fn plain(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            diagnostic: None,
        }
    }

    fn with_diagnostic(message: impl Into<String>, diagnostic: Diagnostic) -> Self {
        Self {
            message: message.into(),
            diagnostic: Some(Box::new(diagnostic)),
        }
    }

    fn append_context(mut self, context: impl AsRef<str>) -> Self {
        self.message = format!("{}; {}", self.message, context.as_ref());
        self
    }

    fn into_view_error(self) -> ScriptViewError {
        match self.diagnostic {
            Some(diagnostic) => ScriptViewError::ScriptDiagnostic {
                message: self.message,
                diagnostic,
            },
            None => ScriptViewError::Resume(self.message),
        }
    }
}

impl From<String> for ScriptFailure {
    fn from(message: String) -> Self {
        Self::plain(message)
    }
}

#[allow(clippy::struct_excessive_bools)]
struct ScriptHostView {
    mount_lease: std::rc::Weak<()>,
    view_id: String,
    window_id: String,
    engine: RuntimeEngine,
    lifecycle: ScriptLifecycle,
    primitives: PrimitiveRegistry,
    last_failure: Option<ScriptFailure>,
    /// Counts failures, so one command can tell whether it failed without
    /// clearing an earlier failure the developer has not seen yet.
    failure_serial: u64,
    /// The `failure_serial` last reported to the Host.
    reported_failure_serial: u64,
    presentation_diagnostics: crate::presentation_diagnostic::PresentationDiagnostics,
    error_reporting: ErrorReporting,
    theme: ThemeVariant,
    theme_handle: ThemeHandle,
    #[cfg(feature = "dev-reload")]
    development: bool,
    #[cfg(feature = "dev-reload")]
    inspector_open: bool,
    timings: Vec<crate::ExecutionTiming>,
    render_statistics: ScriptViewRenderStatistics,
    /// The committed tree and primitives the last frame's walks derived from.
    derived_key: Option<DerivedKey>,
    islands: IslandTable,
    /// What the last frame rendered from, which its islands render from.
    frame: Option<Rc<HostFrame>>,
    overlays: WindowOverlayCoordinator,
    host: ScriptViewHost,
    paint_background: bool,
    show_error_banner: bool,
    window_drag_areas: bool,
    focus_indicators: FocusIndicators,
    /// A navigation key came after the last pointer press, so
    /// [`FocusIndicators::Navigation`] shows indicators.
    navigating: bool,
    content_bounds: Option<Bounds<Pixels>>,
    factory: Rc<ScriptWindowFactory>,
    native_windows: Rc<RefCell<NativeWindowRegistry>>,
    host_focus: FocusHandle,
    focus_handles: BTreeMap<crate::NodeId, FocusHandle>,
    page_focus: BTreeMap<crate::NodeId, (crate::NodeId, FocusHandle)>,
    page_scopes: BTreeMap<crate::NodeId, crate::NodeId>,
    navigation_focus_epoch: u64,
    visible_pages: BTreeSet<crate::NodeId>,
    /// Focus-in and focus-out listeners of each node with a `focus_within_change` handler.
    focus_within_listeners: BTreeMap<crate::NodeId, [Subscription; 2]>,
    scroll_handles: BTreeMap<crate::NodeId, ScrollHandle>,
    scroll_anchors: BTreeMap<crate::NodeId, ScrollAnchor>,
    text_selection: crate::renderer::TextSelectionRegistry,
    last_motion_sample: Option<Instant>,
    /// Motion still runs but the last sample saw the runtime clock where the
    /// one before saw it, so no animation frame was asked for; the next poll
    /// that finds the clock moved repaints instead.
    motion_waits_for_clock: bool,
    state: Rc<Cell<ScriptViewState>>,
    direct_signal_access: Rc<Cell<bool>>,
    pending_interaction_cancels: BTreeSet<crate::interaction::InteractionOwner>,
    activity_wake: crate::async_runtime::AsyncWake,
    _runtime_tasks: HostRuntimeTasks,
    #[allow(dead_code)]
    window_activation: Option<Subscription>,
    window_appearance: Option<Subscription>,
    #[allow(dead_code)]
    window_closed: Option<Subscription>,
    #[cfg(feature = "dev-reload")]
    module_cache: ModuleCompileCache,
    #[cfg(feature = "dev-reload")]
    watcher: Option<FileWatcher>,
    #[cfg(feature = "dev-reload")]
    entry: PathBuf,
    #[cfg(feature = "dev-reload")]
    ui_root: PathBuf,
    #[cfg(feature = "dev-reload")]
    theme_path: PathBuf,
    #[cfg(feature = "dev-reload")]
    style_path: PathBuf,
    #[cfg(feature = "dev-reload")]
    _reload_task: Option<Task<()>>,
    #[cfg(feature = "dev-reload")]
    pending_reload_paths: BTreeSet<PathBuf>,
    #[cfg(feature = "dev-reload")]
    failed_reload_paths: BTreeSet<PathBuf>,
}

fn install_window_lifecycle_hooks(
    entity: &Entity<ScriptHostView>,
    window: &mut Window,
    cx: &mut App,
) {
    let subscription = entity.update(cx, |_, entity_cx| {
        entity_cx.observe_window_activation(window, |view, window, cx| {
            if !window.is_window_active() && view.cancel_view_interaction(window, cx) {
                cx.notify();
            }
        })
    });
    entity.update(cx, |view, _| view.window_activation = Some(subscription));
    let appearance = entity.update(cx, |_, entity_cx| {
        entity_cx.observe_window_appearance(window, |view, window, cx| {
            view.on_window_appearance_changed(window.appearance(), cx);
        })
    });
    entity.update(cx, |view, _| view.window_appearance = Some(appearance));
    let window_id = window.window_handle().window_id();
    let weak = entity.downgrade();
    let closed = cx.on_window_closed(move |cx, closed_id| {
        if closed_id == window_id {
            let weak = weak.clone();
            cx.defer(move |cx| {
                let _ = weak.update(cx, |view, cx| {
                    view.release_view();
                    cx.notify();
                });
            });
        }
    });
    entity.update(cx, |view, _| view.window_closed = Some(closed));
}

struct DirectSignalAccessGuard {
    flag: Rc<Cell<bool>>,
    previous: bool,
}

#[derive(Clone)]
struct PrimitiveRuntimeReader {
    owner: gpui::WeakEntity<ScriptHostView>,
    runtime: Rc<RefCell<UiRuntimeState>>,
    view_id: String,
    lifecycle_access: Rc<Cell<bool>>,
}

impl PrimitiveRuntimeReader {
    fn read<T>(
        &self,
        app: &App,
        query: impl FnOnce(&UiRuntimeState, &str) -> Option<T>,
    ) -> Option<T> {
        if self.lifecycle_access.get() {
            query(&self.runtime.borrow(), &self.view_id)
        } else {
            self.owner
                .read_with(app, |view, _| {
                    query(&view.lifecycle.runtime().borrow(), &view.view_id)
                })
                .ok()
                .flatten()
        }
    }
}

impl Drop for DirectSignalAccessGuard {
    fn drop(&mut self) {
        self.flag.set(self.previous);
    }
}

fn nearest_scroll_ancestor(
    tree: &crate::RetainedUiTree,
    node: crate::NodeId,
) -> Option<crate::NodeId> {
    let mut current = tree.node(node)?.parent();
    while let Some(node) = current {
        let retained = tree.node(node)?;
        if retained.scrollable() {
            return Some(node);
        }
        current = retained.parent();
    }
    None
}

struct ScriptRenderSnapshot {
    now: Instant,
    clock: crate::RuntimeClock,
    motion_preference: crate::MotionPreference,
    motion_quality: crate::MotionQuality,
    assets: AssetRegistry,
    theme: ThemeVariant,
    /// The variants of the component subtrees with a local theme.
    local_themes: crate::theme::LocalThemes,
    motions: BTreeMap<crate::MotionKey, f64>,
    number_motion: Rc<crate::number_motion::NumberMotionFrame>,
    motion_ghosts: Vec<crate::motion::MotionGhost>,
    signals: crate::SignalRegistry,
    geometry: crate::GeometryRegistry,
    pointer_capture: crate::PointerCaptureRegistry,
    virtual_requests: crate::VirtualRequestRegistry,
    direction: TextDirection,
    locale: String,
    number: Option<crate::NumberMetadata>,
}

struct ScriptViewTransaction {
    runtime: crate::UiStateSnapshot,
    engine: crate::engine::RuntimeEngineCheckpoint,
    lifecycle: crate::lifecycle::ScriptLifecycleCheckpoint,
}

fn retained_within(
    tree: &crate::RetainedUiTree,
    node: crate::NodeId,
    ancestor: crate::NodeId,
) -> bool {
    let mut cursor = Some(node);
    while let Some(node) = cursor {
        if node == ancestor {
            return true;
        }
        cursor = tree.node(node).and_then(crate::RetainedNode::parent);
    }
    false
}

fn scoped_focus_target(
    tree: &crate::RetainedUiTree,
    scope: crate::NodeId,
    prefer_invalid: bool,
    eligible: &BTreeSet<crate::NodeId>,
) -> Option<crate::NodeId> {
    if !tree.is_page_visible(scope) {
        return None;
    }
    // Do not focus through a disabled or hidden enclosing control. A pane
    // itself can be inside a disabled form or a withdrawn overlay.
    let mut ancestor = Some(scope);
    while let Some(id) = ancestor {
        let node = tree.node(id)?;
        if node.invisible()
            || ["disabled", "accessibility_hidden"]
                .iter()
                .any(|key| node.attributes().get(*key) == Some(&UiValue::Bool(true)))
        {
            return None;
        }
        ancestor = node.parent();
    }
    let mut pending = vec![(scope, false)];
    let mut first_editor = None;
    let mut heading = None;
    while let Some((id, invalid_parent)) = pending.pop() {
        let Some(node) = tree.node(id) else {
            continue;
        };
        if node.invisible()
            || ["disabled", "accessibility_hidden"]
                .iter()
                .any(|key| node.attributes().get(*key) == Some(&UiValue::Bool(true)))
            || node.attributes().get(crate::retained_page::PAGE_VISIBLE)
                == Some(&UiValue::Bool(false))
        {
            continue;
        }
        let invalid =
            invalid_parent || node.attributes().get("invalid") == Some(&UiValue::Bool(true));
        if eligible.contains(&id)
            && let Some(UiValue::String(role)) = node.attributes().get("role")
        {
            match role.as_str() {
                "text_field" | "combobox" | "spinbutton" | "checkbox" | "radio" | "switch"
                | "slider" => {
                    if !prefer_invalid || invalid {
                        return Some(id);
                    }
                    first_editor.get_or_insert(id);
                }
                "heading" => {
                    heading.get_or_insert(id);
                }
                _ => {}
            }
        }
        let start = pending.len();
        // An overlay's trigger is in this form's flow. Its panel is a
        // separate focus boundary, and can be retained even when closed.
        pending.extend(
            node.children()
                .filter(|child| {
                    node.kind() != crate::UiNodeKindTag::Overlay || child.group() == "trigger"
                })
                .map(|child| (child.node(), invalid)),
        );
        pending[start..].reverse();
    }
    first_editor
        .or(heading)
        .or_else(|| eligible.contains(&scope).then_some(scope))
}

fn retained_depth(tree: &crate::RetainedUiTree, node: crate::NodeId) -> usize {
    let mut depth = 0;
    let mut cursor = Some(node);
    while let Some(node) = cursor {
        depth += 1;
        cursor = tree.node(node).and_then(crate::RetainedNode::parent);
    }
    depth
}

/// A key that moves or uses focus: Tab, an arrow, Home, End, Page Up, Page Down
/// or F6, with Shift at most. With Command, Control or Alt it is a shortcut.
fn is_navigation_key(keystroke: &gpui::Keystroke) -> bool {
    let modifiers = &keystroke.modifiers;
    !(modifiers.control || modifiers.alt || modifiers.platform || modifiers.function)
        && matches!(
            keystroke.key.as_str(),
            "tab"
                | "up"
                | "down"
                | "left"
                | "right"
                | "home"
                | "end"
                | "pageup"
                | "pagedown"
                | "f6"
        )
}

fn handle_tab_navigation(event: &gpui::KeyDownEvent, window: &mut Window, cx: &mut App) {
    if event.keystroke.key.as_str() == "tab" {
        if event.keystroke.modifiers.shift {
            window.focus_prev(cx);
        } else {
            window.focus_next(cx);
        }
        cx.stop_propagation();
    }
}

fn apply_root_text_direction(
    root: gpui::Stateful<gpui::Div>,
    direction: TextDirection,
) -> gpui::Stateful<gpui::Div> {
    match direction {
        TextDirection::LeftToRight => root.text_left(),
        TextDirection::RightToLeft => root.text_right(),
    }
}

/// A view's keyboard handling: its key context, Tab navigation and the actions
/// Host key bindings dispatch to it. The view root carries it, and so does each
/// `layer(...)` the Host portal paints outside the root.
#[derive(Clone)]
struct ViewKeyScope {
    /// Records whether the last input that decides focus indicators was a
    /// navigation key (`true`) or a pointer press (`false`).
    input_modality: ActionListener<bool>,
    dispatch_key_binding: ActionListener<DispatchScriptAction>,
    copy_selected_text: ActionListener<CopySelectedText>,
    navigate_back: ActionListener<NavigateBack>,
    #[cfg(feature = "dev-reload")]
    toggle_inspector: ActionListener<ToggleInspector>,
}

type ActionListener<A> = Rc<dyn Fn(&A, &mut Window, &mut App)>;

impl ViewKeyScope {
    fn new(cx: &mut Context<ScriptHostView>) -> Self {
        Self {
            input_modality: Rc::new(cx.listener(|view, navigating: &bool, _, cx| {
                if view.navigating != *navigating {
                    view.navigating = *navigating;
                    if view.focus_indicators == FocusIndicators::Navigation {
                        cx.notify();
                    }
                }
            })),
            dispatch_key_binding: Rc::new(cx.listener(ScriptHostView::dispatch_key_binding)),
            copy_selected_text: Rc::new(cx.listener(ScriptHostView::copy_selected_text)),
            navigate_back: Rc::new(cx.listener(|view, _: &NavigateBack, window, cx| {
                if !view.propose_navigation_back("keyboard", window, cx) {
                    cx.propagate();
                }
            })),
            #[cfg(feature = "dev-reload")]
            toggle_inspector: Rc::new(cx.listener(ScriptHostView::toggle_inspector)),
        }
    }

    fn apply<E: InteractiveElement>(&self, element: E) -> E {
        let dispatch_key_binding = Rc::clone(&self.dispatch_key_binding);
        let copy_selected_text = Rc::clone(&self.copy_selected_text);
        let navigate_back = Rc::clone(&self.navigate_back);
        let (key_modality, pointer_modality) = (
            Rc::clone(&self.input_modality),
            Rc::clone(&self.input_modality),
        );
        let element = element
            .key_context(HOST_KEY_CONTEXT)
            // Seen before any handler takes the key or the press, and never stopped.
            .capture_key_down(move |event, window, cx| {
                if is_navigation_key(&event.keystroke) {
                    key_modality(&true, window, cx);
                }
            })
            .capture_any_mouse_down(move |_, window, cx| pointer_modality(&false, window, cx))
            .on_key_down(handle_tab_navigation)
            .on_action(move |action: &DispatchScriptAction, window, cx| {
                dispatch_key_binding(action, window, cx);
            })
            .on_action(move |action: &CopySelectedText, window, cx| {
                copy_selected_text(action, window, cx);
            })
            .on_action(move |action: &NavigateBack, window, cx| {
                navigate_back(action, window, cx);
            });
        #[cfg(feature = "dev-reload")]
        let element = {
            let toggle_inspector = Rc::clone(&self.toggle_inspector);
            element.on_action(move |action: &ToggleInspector, window, cx| {
                toggle_inspector(action, window, cx);
            })
        };
        element
    }
}

fn build_host_root(
    host_focus: &FocusHandle,
    theme: &ThemeVariant,
    paint_background: bool,
) -> gpui::Stateful<gpui::Div> {
    // Themes need not use the semantic vocabulary; without it the host keeps
    // GPUI's default text color and paints no background.
    let mut root = div()
        .id("gpui-rhai-host")
        .relative()
        .size_full()
        .track_focus(host_focus);
    if let Some(color) = theme.tokens.color("text_primary") {
        root = root.text_color(rgba(color.as_rgba_hex()));
    }
    match theme.tokens.color("surface") {
        Some(color) if paint_background => root.bg(rgba(color.as_rgba_hex())),
        _ => root,
    }
}

#[cfg(target_os = "macos")]
const fn error_banner_font_family() -> &'static str {
    "Menlo"
}

#[cfg(target_os = "windows")]
const fn error_banner_font_family() -> &'static str {
    "Consolas"
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const fn error_banner_font_family() -> &'static str {
    "DejaVu Sans Mono"
}

fn build_error_banner(
    view_id: &str,
    window_id: &str,
    error: &str,
    theme: &ThemeVariant,
    selection: crate::renderer::TextSelectionRegistry,
    host_focus: FocusHandle,
    on_dismiss: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let selector = format!("gpui-rhai-error-banner:{view_id}");
    let dismiss_selector = format!("gpui-rhai-error-banner-dismiss:{view_id}");
    let accessibility_id = selector.clone();
    let owner = format!("window:{window_id}/view:{view_id}/error-banner");
    let owner_id = owner.clone();
    // The banner is developer-facing and must render with any vocabulary.
    let color = |token: &str, fallback: u32| {
        theme
            .tokens
            .color(token)
            .unwrap_or(crate::Rgba8::from_rgba_hex(fallback))
    };
    let error_text = crate::renderer::selectable_text_element(
        owner,
        error,
        color("selection", 0x3a5f_cd66),
        selection,
        Some(host_focus),
    );
    div()
        .absolute()
        .top_0()
        .left_0()
        .right_0()
        .block_mouse_except_scroll()
        .id(ElementId::Name(accessibility_id.into()))
        .role(Role::Alert)
        .aria_label("Script view error")
        .aria_description(error.to_owned())
        .debug_selector(move || selector.clone())
        .p_2()
        .font_family(error_banner_font_family())
        .text_size(px(12.0))
        .line_height(px(18.0))
        .bg(rgba(color("surface_raised", 0x1f1f_1fff).as_rgba_hex()))
        .text_color(rgba(color("danger", 0xff55_55ff).as_rgba_hex()))
        .border_1()
        .border_color(rgba(color("danger", 0xff55_55ff).as_rgba_hex()))
        .flex()
        .items_start()
        .gap_2()
        .child(div().flex_1().min_w_0().child(error_text))
        .child(
            // The error outlives the transaction that raised it; the
            // developer closes it once read.
            div()
                .id(ElementId::Name(format!("{owner_id}/dismiss").into()))
                .role(Role::Button)
                .aria_label("Dismiss script view error")
                .debug_selector(move || dismiss_selector.clone())
                .flex_none()
                .px_1()
                .cursor_pointer()
                .text_color(rgba(color("text_muted", 0xc8c8_c8ff).as_rgba_hex()))
                .child("Dismiss")
                .on_click(on_dismiss),
        )
        .into_any_element()
}

#[allow(clippy::too_many_lines)]
fn script_node_dispatcher(
    cx: &Context<ScriptHostView>,
    runtime: Rc<RefCell<UiRuntimeState>>,
    direct_signal_access: Rc<Cell<bool>>,
    view_id: &str,
) -> NodeEventDispatcher {
    let script_entity = cx.entity().downgrade();
    let script_owner = script_entity.clone();
    let native_entity = script_entity.clone();
    let signal_entity = script_entity.clone();
    let signal_read_entity = script_entity.clone();
    let signal_read_runtime = Rc::clone(&runtime);
    let signal_read_direct = Rc::clone(&direct_signal_access);
    let geometry_reader = PrimitiveRuntimeReader {
        owner: script_entity.clone(),
        runtime: Rc::clone(&runtime),
        view_id: view_id.to_owned(),
        lifecycle_access: Rc::clone(&direct_signal_access),
    };
    let canvas_geometry_reader = geometry_reader.clone();
    let hitbox_reader = geometry_reader.clone();
    let repeat_click_reader = script_entity.clone();
    let canvas_bounds_reader = geometry_reader.clone();
    NodeEventDispatcher::with_event_names(move |callback, event, payload, target, window, app| {
        let origin = crate::InvocationOrigin::UserInput {
            event: event.to_owned(),
        };
        script_entity
            .update(app, |view, cx| {
                view.handle_node_event(&callback, payload, target, origin, window, cx)
            })
            .unwrap_or_else(|_| crate::EventResponse::new().stop())
    })
    .with_script_owner(move |callback, app| {
        script_owner
            .read_with(app, |view, _| {
                view.state.get() == ScriptViewState::Active
                    && view.lifecycle.validate_callback_owner(callback).is_ok()
            })
            .unwrap_or(false)
    })
    .with_native(move |handler, event, payload, target, window, app| {
        native_entity
            .update(app, |view, cx| {
                view.handle_native_event(&handler, event, payload, target, window, cx)
            })
            .unwrap_or_else(|_| crate::EventResponse::new().stop())
    })
    .with_signal_write(move |updates, app| {
        let stale = updates
            .first()
            .map(|(signal, _)| crate::SignalError::Stale(signal.id().clone()));
        let direct_runtime = Rc::clone(&runtime);
        if direct_signal_access.get() {
            return direct_runtime
                .try_borrow_mut()
                .map_err(|_| stale.expect("non-empty signal patches have a first member"))?
                .signals
                .write_batch_from(&updates, crate::SignalWriter::Primitive);
        }
        signal_entity
            .update(app, |view, cx| {
                let changed = view
                    .lifecycle
                    .runtime()
                    .borrow_mut()
                    .signals
                    .write_batch_from(&updates, crate::SignalWriter::Primitive)?;
                if changed && view.state.get() == ScriptViewState::Active {
                    cx.notify();
                }
                Ok(changed)
            })
            .unwrap_or_else(|_| Err(stale.expect("non-empty signal patches have a first member")))
    })
    .with_signal_read(move |signal, app| {
        if signal_read_direct.get() {
            return signal_read_runtime.borrow().signals.read(signal);
        }
        signal_read_entity
            .read_with(app, |view, _| {
                view.lifecycle.runtime().borrow().signals.read(signal)
            })
            .unwrap_or_else(|_| Err(crate::SignalError::Stale(signal.id().clone())))
    })
    .with_element_geometry(move |reference, app| {
        geometry_reader.read(app, |runtime, view_id| {
            let node = runtime.element_refs.resolve(reference).ok()?;
            runtime.geometry_for(Some(view_id)).presented(node).ok()
        })
    })
    .with_element_hitbox(move |reference, app| {
        hitbox_reader.read(app, |runtime, view_id| {
            let node = runtime.element_refs.resolve(reference).ok()?;
            runtime.geometry_for(Some(view_id)).hitbox(node)
        })
    })
    .with_repeat_click(cx.entity_id(), move |owner, app| {
        repeat_click_reader
            .read_with(app, |view, _| {
                if view.state.get() != ScriptViewState::Active
                    || view.pending_interaction_cancels.contains(owner)
                {
                    return None;
                }
                let node = owner.retained_node()?;
                let tree = view.lifecycle.retained();
                if !tree.is_page_visible(node) {
                    return None;
                }
                let retained = tree.node(node)?;
                if retained.attributes().get("repeat_press") != Some(&UiValue::Bool(true)) {
                    return None;
                }
                let mut ancestor = Some(retained);
                while let Some(node) = ancestor {
                    if node.attributes().get("disabled") == Some(&UiValue::Bool(true)) {
                        return None;
                    }
                    ancestor = node.parent().and_then(|parent| tree.node(parent));
                }
                let bindings = retained.event_handlers("click");
                (!bindings.is_empty()).then(|| crate::renderer::RepeatClickRoute {
                    bindings: bindings.to_vec(),
                    payload: retained
                        .node_payload("click")
                        .cloned()
                        .unwrap_or(UiValue::Null),
                })
            })
            .ok()
            .flatten()
    })
    .with_canvas_local_point(move |reference, point, app| {
        canvas_geometry_reader.read(app, |runtime, view_id| {
            let node = runtime.element_refs.resolve(reference).ok()?;
            let geometry = runtime.geometry_for(Some(view_id));
            let drawable = geometry.canvas_drawable(node)?;
            let extent = drawable.bounds.layout;
            let before_motion = crate::canvas::canvas_motion_affine(
                extent.width,
                extent.height,
                geometry.canvas_transform(node),
            )
            .inverse()?
            .map_point(drawable.local_point(point)?);
            drawable.viewport?.source_point(before_motion)
        })
    })
    .with_canvas_geometry(move |reference, app| {
        canvas_bounds_reader.read(app, |runtime, view_id| {
            let node = runtime.element_refs.resolve(reference).ok()?;
            runtime.geometry_for(Some(view_id)).canvas_drawable(node)
        })
    })
}

const fn system_appearance(appearance: WindowAppearance) -> SystemAppearance {
    match appearance {
        WindowAppearance::Dark | WindowAppearance::VibrantDark => SystemAppearance::Dark,
        WindowAppearance::Light | WindowAppearance::VibrantLight => SystemAppearance::Light,
    }
}

fn resolve_root_theme(
    lifecycle: &ScriptLifecycle,
    fallback: &ThemeVariant,
    appearance: SystemAppearance,
) -> ThemeVariant {
    let runtime = lifecycle.runtime();
    resolve_root_theme_from_runtime(
        &runtime.borrow(),
        lifecycle.root_path(),
        lifecycle.window_id().unwrap_or_default(),
        appearance,
        fallback,
    )
}

fn theme_handles_for_lifecycle(
    lifecycle: &ScriptLifecycle,
    fallback: &ThemeVariant,
    window: &Window,
    cx: &mut App,
) -> (ThemeHandle, ThemeHandle) {
    let handle = ThemeHandle::new(
        resolve_root_theme(lifecycle, fallback, system_appearance(window.appearance())),
        cx,
    );
    (handle.clone(), handle)
}

fn attach_script_view_focus(
    host: &ScriptViewHost,
    view_id: &str,
    entity: &Entity<ScriptHostView>,
    cx: &App,
) {
    host.attach_view_focus(view_id, entity.read(cx).host_focus.clone());
    if let Some(view) = host.inner.borrow_mut().views.get_mut(view_id) {
        view.entity = Some(entity.downgrade());
    }
}

fn mounted_script_view_handle(
    entity: Entity<ScriptHostView>,
    theme: ThemeHandle,
    host: ScriptViewHost,
    config: ScriptViewConfig,
    state: Rc<Cell<ScriptViewState>>,
    mount_lease: std::rc::Weak<()>,
) -> ScriptViewHandle {
    ScriptViewHandle(Rc::new(ScriptViewHandleInner {
        entity,
        theme,
        host,
        view_id: config.view_id,
        state,
        measured_bounds: Rc::new(Cell::new(None)),
        mount_lease,
    }))
}

fn mount_prepared_lifecycle(
    factory: &ScriptWindowFactory,
    engine: &mut RuntimeEngine,
    host: &ScriptViewHost,
    view_id: &str,
    window_id: &str,
    policy: WindowCommandPolicy,
    lease: &std::rc::Weak<()>,
) -> Result<ScriptLifecycle, ScriptViewError> {
    factory
        .mount_lifecycle(
            engine,
            factory.program(),
            view_id,
            window_id,
            policy,
            true,
            Some(lease),
        )
        .inspect_err(|_| {
            host.unregister_view(view_id, lease);
            factory.runtime.borrow_mut().windows.remove(window_id);
        })
}

fn resolve_root_theme_from_runtime(
    runtime: &UiRuntimeState,
    root: &ComponentInstancePath,
    window_id: &str,
    appearance: SystemAppearance,
    fallback: &ThemeVariant,
) -> ThemeVariant {
    runtime
        .theme
        .as_ref()
        .and_then(|themes| themes.resolve(Some(window_id), Some(root), appearance).ok())
        .map_or_else(|| fallback.clone(), |resolved| resolved.variant().clone())
}

impl Render for ScriptHostView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::app::read_host_frame_epoch(cx);
        if self.state.get() != ScriptViewState::Active {
            return div().into_any_element();
        }
        let started = Instant::now();
        let element = self.render_active(window, cx);
        self.render_statistics.host_renders += 1;
        self.render_statistics.host_render_time += started.elapsed();
        element
    }
}

impl ScriptHostView {
    #[allow(clippy::too_many_lines)]
    fn render_active(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        self.consume_pending_interaction_cancel(window, cx);
        self.prepare_host_render(window, cx);
        self.consume_pending_interaction_cancel(window, cx);
        // Every failure since the last frame, from events, effects or this
        // render's preparation, reaches the Host once.
        self.report_new_failure(cx);
        self.primitives.set_generation(self.lifecycle.generation());
        let motion_root = format!("window:{}/view:{}/root", self.window_id, self.view_id);
        let (motion_active, committed_motion_events) = self.sample_motion_frame(&motion_root);
        let request_motion_frame = Self::request_presentation_motion_frame(cx);
        let dispatcher = script_node_dispatcher(
            cx,
            self.lifecycle.runtime(),
            Rc::clone(&self.direct_signal_access),
            &self.view_id,
        )
        .with_paint_motion(self.paint_motion_driver(Rc::clone(&request_motion_frame)))
        .with_size_motion(self.layout_size_motion_driver(Rc::clone(&request_motion_frame)))
        .with_native_progress(self.native_progress_driver(request_motion_frame))
        .with_presentation_sink(
            self.presentation_diagnostics
                .sink(self.lifecycle.generation()),
        );
        #[cfg(not(feature = "vendor-gpui"))]
        let dispatcher = dispatcher.with_paint_text_sample(self.paint_text_sample_driver());
        let appearance = system_appearance(window.appearance());
        let snapshot = self.render_snapshot(appearance);
        self.presentation_diagnostics
            .retain_nodes(|node| snapshot.geometry.get(node).is_some());
        self.publish_theme_after_render(&snapshot.theme, cx);
        let a11y_active = window.is_a11y_active();
        let interactions = self.host.interactions();
        let mut semantics = self.lifecycle.semantics().clone();
        if a11y_active {
            semantics.apply_primitive_projections(
                self.primitives
                    .accessibility_projections(self.lifecycle.retained(), cx),
            );
        }
        let focus_path = self.focus_path(window);
        let focus_indicators = self.focus_indicators_shown(&focus_path);
        let frame = Rc::new(HostFrame {
            number: self.islands.next_frame(),
            snapshot,
            dispatcher,
            interactions,
            semantics,
            focus_path,
            focus_indicators,
            motion_root,
            a11y_active,
            focus_owners: BTreeMap::new(),
        });
        self.frame = Some(Rc::clone(&frame));
        let (content, anchored) = self.build_content(&frame, None, window, cx);
        let content = match anchored {
            Some(ContentAnchor { width, pinned }) if self.islands.root_width == RootWidth::Host => {
                ReanchoredContent {
                    child: content,
                    width,
                    pinned,
                    laid_out_width: Rc::clone(&self.islands.laid_out_width),
                    view: cx.entity().downgrade(),
                    frame: Rc::clone(&frame),
                }
                .into_any_element()
            }
            _ => content,
        };
        self.report_presentation_diagnostics(cx);
        let snapshot = &frame.snapshot;
        let error_banner = match (&self.last_failure, self.show_error_banner) {
            (Some(failure), true) => Some(build_error_banner(
                &self.view_id,
                &self.window_id,
                &failure.message,
                &snapshot.theme,
                self.text_selection.clone(),
                self.host_focus.clone(),
                cx.listener(|view, _, _, cx| {
                    view.clear_failure();
                    cx.notify();
                }),
            )),
            _ => None,
        };
        let motion_ghosts = {
            let resources = frame.resources(self);
            snapshot
                .motion_ghosts
                .iter()
                .map(|ghost| {
                    crate::renderer::render_motion_ghost(
                        ghost,
                        &snapshot.theme,
                        &self.primitives,
                        &resources,
                    )
                })
                .collect::<Vec<_>>()
        };
        #[cfg(feature = "dev-reload")]
        let runtime = self.lifecycle.runtime();
        #[cfg(feature = "dev-reload")]
        let inspector = self.inspector_element(&runtime, &snapshot.theme);
        let text_selection = self.text_selection.clone();
        let (down, up, up_outside) = (
            Rc::clone(&self.islands.pressed),
            Rc::clone(&self.islands.pressed),
            Rc::clone(&self.islands.pressed),
        );
        let root = build_host_root(&self.host_focus, &snapshot.theme, self.paint_background)
            .on_mouse_down(MouseButton::Left, move |event, window, _| {
                if text_selection.clear_outside(event.position) {
                    window.refresh();
                }
            })
            .capture_any_mouse_down(move |_, _, _| down.set(true))
            .capture_any_mouse_up(move |_, _, _| up.set(false))
            .on_mouse_up_out(MouseButton::Left, move |_, _, _| up_outside.set(false))
            .child(content)
            .children(motion_ghosts)
            .children({
                #[cfg(feature = "dev-reload")]
                {
                    inspector
                }
                #[cfg(not(feature = "dev-reload"))]
                {
                    Option::<gpui::AnyElement>::None
                }
            })
            // A rejected transaction must not move the last good content
            // or reparent an active input owner under the diagnostic.
            .children(error_banner);
        let root = apply_root_text_direction(root, snapshot.direction);
        let key_scope = ViewKeyScope::new(cx);
        let root = key_scope.apply(root);
        self.overlays.set_layer_key_scope(
            &self.view_id,
            Rc::new(move |layer: gpui::Div| key_scope.apply(layer)),
        );
        let has_committed_motion_events = !committed_motion_events.is_empty();
        cx.on_next_frame(window, move |view, _, cx| {
            view.lifecycle
                .runtime()
                .borrow()
                .geometry_for(Some(&view.view_id))
                .finish_frame();
            view.deliver_committed_motion_events(committed_motion_events, cx);
        });
        if motion_active || has_committed_motion_events {
            window.request_animation_frame();
        }
        crate::renderer::pointer_capture_router_element(
            root.into_any_element(),
            &self.view_id,
            self.lifecycle.retained(),
            &frame.dispatcher,
            &snapshot.pointer_capture,
            &snapshot.geometry,
            &self.scroll_handles,
            frame.interactions.clone(),
        )
    }

    /// The retained tree's elements for `frame`, with the root width its islands
    /// anchor on (`laid_out_width`, else the last one) and whether one of them
    /// was pinned, when the root anchors them.
    fn build_content(
        &mut self,
        frame: &Rc<HostFrame>,
        laid_out_width: Option<u32>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> (AnyElement, Option<ContentAnchor>) {
        let islands = self.island_frame(frame, laid_out_width, window, cx);
        let build_started = Instant::now();
        let content = self.lifecycle.retained().root().map_or_else(
            || div().child("Script view has no root").into_any_element(),
            |_| {
                let mut resources = frame.resources(self);
                resources.islands = islands.as_ref();
                GpuiNodeRenderer::render_retained_with_window_runtime(
                    self.lifecycle.retained(),
                    &frame.snapshot.theme,
                    &InteractionState::default(),
                    &self.primitives,
                    &resources,
                )
            },
        );
        self.render_statistics.build_time += build_started.elapsed();
        #[allow(clippy::cast_possible_truncation)]
        let anchored = islands.and_then(|islands| {
            islands.root_anchor.map(|anchor| ContentAnchor {
                width: anchor as u32,
                pinned: Rc::clone(&islands.pinned),
            })
        });
        (content, anchored)
    }

    /// This frame's cache islands: the plan of the committed tree, made again
    /// after a commit, and what every island's render depends on beyond its
    /// subtree. `None` when the view embeds none.
    fn island_frame(
        &mut self,
        frame: &HostFrame,
        laid_out_width: Option<u32>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<crate::island::IslandFrame> {
        let policy = self.islands.policy;
        if !policy.enabled {
            return None;
        }
        let tree = self.lifecycle.retained();
        let planned = (self.lifecycle.generation(), self.lifecycle.revision());
        let generation_changed =
            self.islands.planned.map(|(generation, _)| generation) != Some(planned.0);
        // A new plan moves the elements of the islands it changes to other
        // GPUI element ids, which would drop a click in progress: while a
        // button is down, the islands of the last plan stay.
        if self.islands.planned != Some(planned)
            && (generation_changed || !self.islands.pressed.get())
        {
            if generation_changed {
                self.islands.entries.clear();
            }
            let entries = &mut self.islands.entries;
            let roots = crate::island::plan(tree, policy.min_nodes, |id| entries.contains_key(&id));
            entries.retain(|id, _| roots.contains(id));
            let host = cx.weak_entity();
            for root in roots {
                entries.entry(root).or_insert_with(|| {
                    let slot = Rc::default();
                    let island = cx.new(|_| RetainedIsland {
                        host: host.clone(),
                        slot: Rc::clone(&slot),
                    });
                    (
                        island.clone(),
                        crate::island::IslandEntry {
                            view: island.into(),
                            slot,
                        },
                    )
                });
            }
            self.islands.planned = Some(planned);
        }
        if self.islands.entries.is_empty() {
            return None;
        }
        // Reading every island keeps it among the entities the window tracks,
        // so a notify from GPUI inside a replayed island still reaches it.
        for (island, _) in self.islands.entries.values() {
            island.read(cx);
        }
        let snapshot = &frame.snapshot;
        let fingerprint = crate::island::FrameFingerprint {
            generation: planned.0,
            theme: snapshot.theme.clone(),
            local_themes: snapshot.local_themes.clone(),
            locale: snapshot.locale.clone(),
            number: snapshot.number.clone(),
            motion_preference: snapshot.motion_preference,
            motion_quality: snapshot.motion_quality,
            primitives: self.primitives.epoch(),
            window_drag: self.window_drag_areas,
            rem_bits: f32::from(window.rem_size()).to_bits(),
            scale_bits: window.scale_factor().to_bits(),
        };
        let fingerprint = match &self.islands.fingerprint {
            Some(previous) if **previous == fingerprint => Rc::clone(previous),
            _ => Rc::new(fingerprint),
        };
        self.islands.fingerprint = Some(Rc::clone(&fingerprint));
        // The viewport is the width of a view that fills its window. A Host
        // that sizes the view can resize it within one viewport, so its anchor
        // also holds the width the root last laid out at.
        let viewport = f32::from(window.viewport_size().width).to_bits();
        let root_anchor = match self.islands.root_width {
            RootWidth::Content => None,
            RootWidth::Window => Some(u64::from(viewport)),
            RootWidth::Host => {
                let width = laid_out_width
                    .or_else(|| self.islands.laid_out_width.get())
                    .unwrap_or(viewport);
                Some((u64::from(viewport) << 32) | u64::from(width))
            }
        };
        let mut islands = crate::island::IslandFrame {
            frame: frame.number,
            policy,
            fingerprint,
            revision: planned.1,
            entries: self
                .islands
                .entries
                .iter()
                .map(|(id, (_, entry))| (*id, entry.clone()))
                .collect(),
            counters: Rc::clone(&self.islands.counters),
            root_anchor,
            pinned: Rc::default(),
            motions: BTreeMap::new(),
            motion_unknown: false,
        };
        islands.assign_motions(tree, &snapshot.motions, &frame.motion_root);
        Some(islands)
    }
}

/// What one frame of a view rendered from, kept for the cache islands it
/// embeds: they render after the view, from the same frame.
struct HostFrame {
    number: u64,
    snapshot: ScriptRenderSnapshot,
    dispatcher: NodeEventDispatcher,
    interactions: crate::interaction::WindowInteractionCoordinator,
    semantics: crate::CommittedSemanticFrame,
    focus_path: Vec<crate::NodeId>,
    /// Whether focus styles paint this frame ([`ScriptViewConfig::focus_indicators`]).
    focus_indicators: bool,
    motion_root: String,
    a11y_active: bool,
    /// The view renders its retained tree, where owners are found by walking
    /// ancestors; only slot content carries an owner map.
    focus_owners: BTreeMap<crate::NodeId, FocusHandle>,
}

impl HostFrame {
    fn resources<'a>(
        &'a self,
        view: &'a ScriptHostView,
    ) -> crate::renderer::WindowRenderResources<'a> {
        let snapshot = &self.snapshot;
        crate::renderer::WindowRenderResources {
            now: snapshot.now,
            clock: &snapshot.clock,
            motion_preference: snapshot.motion_preference,
            motion_quality: snapshot.motion_quality,
            assets: &snapshot.assets,
            dispatcher: &self.dispatcher,
            overlays: &view.overlays,
            interactions: &self.interactions,
            motions: &snapshot.motions,
            number_motion: Some(&snapshot.number_motion),
            signals: &snapshot.signals,
            geometry: &snapshot.geometry,
            table_resize_viewport: None,
            pointer_capture: &snapshot.pointer_capture,
            focus_handles: &view.focus_handles,
            focus_owners: &self.focus_owners,
            scroll_handles: &view.scroll_handles,
            scroll_anchors: &view.scroll_anchors,
            wheel_parents: &[],
            key_captures: &[],
            intrinsic_size: None,
            virtual_requests: &snapshot.virtual_requests,
            text_selection: &view.text_selection,
            host_focus: Some(&view.host_focus),
            direction: snapshot.direction,
            locale: &snapshot.locale,
            number: snapshot.number.as_ref(),
            ambient_text_color: None,
            environment: crate::Environment::EMPTY,
            inherited_disabled: false,
            focus_path: &self.focus_path,
            focus_indicators: self.focus_indicators,
            owner_focused: false,
            root_path: &self.motion_root,
            view_id: &view.view_id,
            semantics: &self.semantics,
            a11y_active: self.a11y_active,
            window_drag: view.window_drag_areas,
            islands: None,
            theme_scopes: (!snapshot.local_themes.is_empty()).then_some(&snapshot.local_themes),
        }
    }
}

/// What the width of a view's root follows, which decides the width anchor
/// of the islands under it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RootWidth {
    /// Its content: only explicit widths anchor islands.
    Content,
    /// Its window: the viewport's width anchors the root.
    Window,
    /// The Host, which may resize it without resizing the window: the width
    /// the root last laid out at anchors it, checked again in the frame
    /// ([`ReanchoredContent`]).
    Host,
}

/// A view's cache islands ([`crate::island`]) across frames.
struct IslandTable {
    policy: crate::island::IslandPolicy,
    root_width: RootWidth,
    /// The width (`f32` bits) a Host-sized root last laid out at.
    laid_out_width: Rc<Cell<Option<u32>>>,
    /// The committed tree (generation and revision) the plan was made from.
    planned: Option<(crate::ScriptGeneration, u64)>,
    entries: BTreeMap<crate::NodeId, (Entity<RetainedIsland>, crate::island::IslandEntry)>,
    fingerprint: Option<Rc<crate::island::FrameFingerprint>>,
    counters: Rc<RefCell<crate::island::IslandCounters>>,
    frames: u64,
    /// A mouse button went down in the view and has not come up.
    pressed: Rc<Cell<bool>>,
}

impl IslandTable {
    fn new(config: Option<bool>, root_width: RootWidth) -> Self {
        let policy = crate::island::IslandPolicy::resolve(config);
        // Aggressive mode takes a view that a Host lays out as sized by it.
        let root_width = if root_width == RootWidth::Content && policy.anchor_hosted_root {
            RootWidth::Host
        } else {
            root_width
        };
        Self {
            policy,
            root_width,
            laid_out_width: Rc::default(),
            planned: None,
            entries: BTreeMap::new(),
            fingerprint: None,
            counters: Rc::default(),
            frames: 0,
            pressed: Rc::default(),
        }
    }

    const fn next_frame(&mut self) -> u64 {
        self.frames += 1;
        self.frames
    }
}

/// A cache island's view: its root, rendered from the frame its view last
/// rendered with what the root inherits there.
struct RetainedIsland {
    host: gpui::WeakEntity<ScriptHostView>,
    slot: Rc<RefCell<crate::island::IslandSlot>>,
}

impl Render for RetainedIsland {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(host) = self.host.upgrade() else {
            return gpui::Empty.into_any_element();
        };
        let host = host.read(cx);
        let (capture, root_width) = {
            let slot = self.slot.borrow();
            (
                slot.capture.clone(),
                slot.render_bounds.map(|bounds| bounds.size.width),
            )
        };
        let (Some(frame), Some(capture)) = (host.frame.as_deref(), capture) else {
            return gpui::Empty.into_any_element();
        };
        let started = Instant::now();
        let tree = host.lifecycle.retained();
        let element = GpuiNodeRenderer::render_island_root(
            tree,
            &frame.snapshot.theme,
            &host.primitives,
            &frame.resources(host),
            &capture,
            root_width,
        );
        self.slot.borrow_mut().rendered(frame.number, tree);
        host.islands.counters.borrow_mut().render_time += started.elapsed();
        element
    }
}

fn native_lifecycle_error(
    operation: &str,
    error: &crate::PrimitiveError,
    rollback: Option<&crate::PrimitiveError>,
) -> String {
    rollback.map_or_else(
        || format!("native primitive {operation} failed: {error}"),
        |rollback| {
            format!("native primitive {operation} failed: {error}; compensation failed: {rollback}")
        },
    )
}

impl ScriptHostView {
    fn on_window_appearance_changed(
        &mut self,
        appearance: WindowAppearance,
        cx: &mut Context<Self>,
    ) {
        if self.state.get() == ScriptViewState::Disposed {
            return;
        }
        let changed = self
            .lifecycle
            .runtime()
            .borrow_mut()
            .update_window_appearance(&self.window_id, system_appearance(appearance));
        if changed && self.state.get() == ScriptViewState::Active {
            // Ingest before scheduling normal transactional work. Do not run
            // Rhai or effects inside GPUI's appearance observer delivery.
            // Defer with a weak entity; poll_async rechecks current lifecycle.
            let owner = cx.weak_entity();
            cx.defer(move |cx| {
                let _ = owner.update(cx, Self::poll_async);
            });
            cx.notify();
        }
        // Suspended views retain the new environment/dirty owners for resume;
        // no script, effect or animation is activated by this notification.
    }

    fn sample_motion_frame(&mut self, domain: &str) -> (bool, Vec<crate::MotionTimelineEvent>) {
        let runtime = self.lifecycle.runtime();
        let mut runtime = runtime.borrow_mut();
        let now = runtime.clock.now();
        let clock_advanced = self.last_motion_sample != Some(now);
        self.last_motion_sample = Some(now);
        let tree = self.lifecycle.retained();
        runtime.motions.retain_paint_owners(domain, |owner, kind| {
            tree.snapshot_node(owner).is_some_and(|node| match kind {
                crate::motion::PaintOwnerKind::IntrinsicSize => {
                    crate::paint_motion::layout_size(node).is_some()
                }
                crate::motion::PaintOwnerKind::ElementPaint => {
                    crate::paint_motion::transition(node).is_some()
                }
                crate::motion::PaintOwnerKind::InlineUnderline => {
                    if node.attributes().get(crate::node::INLINE_UNDERLINE_MOTION)
                        != Some(&UiValue::Bool(true))
                        || !tree.is_page_visible(owner)
                    {
                        return false;
                    }
                    let mut ancestor = tree.node(owner);
                    while let Some(current) = ancestor {
                        if current.invisible()
                            || current.attributes().get("disabled") == Some(&UiValue::Bool(true))
                        {
                            return false;
                        }
                        ancestor = current.parent().and_then(|parent| tree.node(parent));
                    }
                    true
                }
            })
        });
        runtime.motions.retain_native_progress(domain, |node| {
            tree.node(node).is_some() && tree.is_page_visible(node)
        });
        let (frame, events) = sample_motion_domain(&mut runtime, domain, now);
        self.motion_waits_for_clock = frame.needs_frame && !clock_advanced;
        (clock_advanced && frame.needs_frame, events)
    }

    fn paint_motion_driver(
        &self,
        request: Rc<dyn Fn(&Window)>,
    ) -> impl Fn(
        &str,
        crate::NodeId,
        &mut crate::presentation_backend::ComputedPaint,
        crate::paint_motion::PaintTransition,
        Instant,
        &mut Window,
    ) + use<> {
        let state = Rc::downgrade(&self.lifecycle.runtime());
        let mounted = Rc::clone(&self.state);
        move |path, node, paint, transition, now, window| {
            if mounted.get() != ScriptViewState::Active {
                return;
            }
            let Some(state) = state.upgrade() else {
                return;
            };
            let parent = window.text_style().color;
            let Ok(mut runtime) = state.try_borrow_mut() else {
                return;
            };
            if runtime
                .motions
                .present_paint(path, node, paint, parent, transition, now)
            {
                request(window);
            }
        }
    }

    #[cfg(not(feature = "vendor-gpui"))]
    fn paint_text_sample_driver(&self) -> Rc<crate::renderer::PaintTextSampleFn> {
        let state = Rc::downgrade(&self.lifecycle.runtime());
        Rc::new(move |path, parent, now| {
            state
                .upgrade()?
                .try_borrow()
                .ok()?
                .motions
                .sample_paint_text(path, parent, now)
        })
    }

    fn layout_size_motion_driver(
        &self,
        request: Rc<dyn Fn(&Window)>,
    ) -> Rc<crate::renderer::LayoutSizeMotionFn> {
        let state = Rc::downgrade(&self.lifecycle.runtime());
        let mounted = Rc::clone(&self.state);
        Rc::new(move |path, node, size, transition, now, window| {
            if mounted.get() != ScriptViewState::Active {
                return None;
            }
            let state = state.upgrade()?;
            let mut runtime = state.try_borrow_mut().ok()?;
            let (sample, started) = runtime
                .motions
                .present_layout_size(path, node, size, transition, now);
            if started {
                request(window);
            }
            sample
        })
    }

    fn request_presentation_motion_frame(cx: &Context<Self>) -> Rc<dyn Fn(&Window)> {
        let view = cx.entity().downgrade();
        let queued = Cell::new(false);
        Rc::new(move |window| {
            if !queued.replace(true) {
                let view = view.clone();
                window.on_next_frame(move |_, cx| {
                    let _ = view.update(cx, |host, cx| {
                        if host.state.get() == ScriptViewState::Active {
                            cx.notify();
                        }
                    });
                });
            }
        })
    }

    fn native_progress_driver(
        &self,
        request: Rc<dyn Fn(&Window)>,
    ) -> Rc<crate::renderer::NativeProgressFn> {
        let state = Rc::downgrade(&self.lifecycle.runtime());
        let mounted = Rc::clone(&self.state);
        Rc::new(move |scope, lane, progress, window| {
            let Some(state) = state
                .upgrade()
                .filter(|_| mounted.get() == ScriptViewState::Active)
            else {
                return 1.;
            };
            let Ok(mut runtime) = state.try_borrow_mut() else {
                return 1.;
            };
            let (sample, started) = runtime
                .motions
                .present_native_progress(scope, lane, progress);
            if started {
                request(window);
            }
            sample
        })
    }

    fn deliver_committed_motion_events(
        &mut self,
        events: Vec<crate::MotionTimelineEvent>,
        cx: &mut Context<Self>,
    ) {
        match self.state.get() {
            ScriptViewState::Suspended => {
                self.lifecycle
                    .runtime()
                    .borrow_mut()
                    .motions
                    .prepend_timeline_events(events);
                return;
            }
            ScriptViewState::Disposed => return,
            ScriptViewState::Active => {}
        }
        let mut changed = false;
        let mut first_error = None;
        for event in events {
            if event.callback.is_none() {
                continue;
            }
            let result = self.run_script_transaction(|view| {
                let callback_changed = view.invoke_motion_timeline_callback(event)?;
                let mut work_changed = view.invoke_pending_effects()?;
                work_changed |= view
                    .lifecycle
                    .render_dirty(&mut view.engine)
                    .map_err(|error| view.lifecycle_failure(&error, None))?;
                Ok(callback_changed || work_changed)
            });
            match result {
                Ok(event_changed) => changed |= event_changed,
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        if let Some(error) = first_error {
            self.set_failure(error);
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }

    fn lifecycle_failure(
        &self,
        error: &crate::LifecycleError,
        component: Option<&ComponentInstancePath>,
    ) -> ScriptFailure {
        self.lifecycle_failure_with_engine(&self.engine, error, component)
    }

    fn lifecycle_failure_with_engine(
        &self,
        engine: &RuntimeEngine,
        error: &crate::LifecycleError,
        component: Option<&ComponentInstancePath>,
    ) -> ScriptFailure {
        let message = error.to_string();
        if let crate::LifecycleError::Runtime(runtime_error) = error
            && let Ok(context) = self.lifecycle.diagnostic_context(engine, component)
        {
            return ScriptFailure::with_diagnostic(
                message,
                Diagnostic::from_runtime(runtime_error, &context),
            );
        }
        ScriptFailure::plain(message)
    }

    #[cfg(feature = "dev-reload")]
    fn runtime_failure_with_engine(
        &self,
        engine: &RuntimeEngine,
        error: &RuntimeError,
        component: Option<&ComponentInstancePath>,
    ) -> ScriptFailure {
        let message = error.to_string();
        match self.lifecycle.diagnostic_context(engine, component) {
            Ok(context) => {
                ScriptFailure::with_diagnostic(message, Diagnostic::from_runtime(error, &context))
            }
            Err(_) => ScriptFailure::plain(message),
        }
    }

    fn set_failure(&mut self, failure: ScriptFailure) {
        self.failure_serial += 1;
        self.last_failure = Some(failure);
        // A physical hold must not automatically retry a failed transaction
        // at the repeat rate. Keep normal recovery available on a new press.
        self.pending_interaction_cancels.extend(
            self.host
                .interactions()
                .active_owners(&self.view_id)
                .into_iter()
                .filter(crate::interaction::InteractionOwner::is_repeat_press),
        );
    }

    fn set_plain_failure(&mut self, message: impl Into<String>) {
        self.set_failure(ScriptFailure::plain(message));
    }

    fn clear_failure(&mut self) {
        self.last_failure = None;
    }

    fn failure_message(&self) -> Option<String> {
        self.last_failure
            .as_ref()
            .map(|failure| failure.message.clone())
    }

    /// The failure recorded after `serial` was read, if any.
    fn failure_since(&self, serial: u64) -> Option<String> {
        if self.failure_serial == serial {
            None
        } else {
            self.failure_message()
        }
    }

    /// Report a failure recorded since the last report: to stderr when
    /// mirroring, and to the Host's observer after this frame, when the view
    /// is no longer borrowed and the observer may read its handle.
    fn report_new_failure(&mut self, cx: &mut Context<Self>) {
        if self.failure_serial == self.reported_failure_serial {
            return;
        }
        self.reported_failure_serial = self.failure_serial;
        let Some(failure) = &self.last_failure else {
            return;
        };
        self.report_to_host(
            ScriptErrorReport {
                domain: ScriptErrorDomain::Transaction,
                view_id: self.view_id.clone(),
                message: failure.message.clone(),
                diagnostic: failure.diagnostic.as_deref().cloned(),
                presentation: None,
            },
            cx,
        );
    }

    fn report_presentation_diagnostics(&self, cx: &mut Context<Self>) {
        // A reload may commit before the next presentation/pump turn.
        // Invalidate queued reports from that old generation before delivery.
        self.presentation_diagnostics
            .sink(self.lifecycle.generation());
        for diagnostic in self.presentation_diagnostics.drain() {
            self.report_to_host(
                ScriptErrorReport {
                    domain: ScriptErrorDomain::Presentation,
                    view_id: self.view_id.clone(),
                    message: diagnostic.message.clone(),
                    diagnostic: None,
                    presentation: Some(diagnostic),
                },
                cx,
            );
        }
    }

    fn report_to_host(&self, report: ScriptErrorReport, cx: &mut Context<Self>) {
        if self.error_reporting.stderr {
            if report.domain == ScriptErrorDomain::Transaction {
                eprintln!("gpui-rhai: view `{}`: {}", report.view_id, report.message);
            } else {
                eprintln!(
                    "gpui-rhai: view `{}` [presentation]: {}",
                    report.view_id, report.message
                );
            }
        }
        if let Some(ErrorObserver(observer)) = self.error_reporting.observer.clone() {
            cx.defer(move |cx| observer(&report, cx));
        }
    }

    fn publish_theme_after_render(&self, theme: &ThemeVariant, cx: &mut Context<Self>) {
        if self.theme_handle.matches(theme, cx) {
            return;
        }
        let handle = self.theme_handle.clone();
        let theme = theme.clone();
        cx.defer(move |cx| handle.publish(theme, cx));
    }

    fn execute_automation(
        &mut self,
        command: crate::AutomationCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<crate::AutomationResult, ScriptViewError> {
        let serial = self.failure_serial;
        match command {
            crate::AutomationCommand::Dispatch {
                locator,
                event,
                payload,
            } => self.automation_dispatch(&locator, &event, payload, window, cx),
            crate::AutomationCommand::Action { id, payload } => {
                let action = ActionId::parse(&id)?;
                let invocation = self
                    .lifecycle
                    .runtime()
                    .borrow()
                    .actions
                    .dispatch(&action, payload.unwrap_or(UiValue::Null))?;
                let _ = self.handle_node_event(
                    &invocation.callback,
                    invocation.payload,
                    None,
                    crate::InvocationOrigin::Automation,
                    window,
                    cx,
                );
                if let Some(error) = self.failure_since(serial) {
                    return Err(crate::AutomationError::Command(error).into());
                }
                Ok(crate::AutomationResult::Action { id })
            }
            crate::AutomationCommand::AdvanceTime { millis } => {
                let duration = Duration::from_millis(millis);
                let clock = self.lifecycle.runtime().borrow().clock.clone();
                if !clock.advance(duration) {
                    return Err(crate::AutomationError::ClockNotControllable.into());
                }
                self.poll_async(cx);
                if let Some(error) = self.failure_since(serial) {
                    return Err(crate::AutomationError::Command(error).into());
                }
                Ok(crate::AutomationResult::Advanced { millis })
            }
            crate::AutomationCommand::Snapshot | crate::AutomationCommand::Query { .. } => {
                unreachable!("read-only automation commands are handled by ScriptViewHandle")
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    fn automation_dispatch(
        &mut self,
        locator: &crate::AutomationLocator,
        event: &str,
        payload: Option<UiValue>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<crate::AutomationResult, ScriptViewError> {
        let serial = self.failure_serial;
        let runtime = self.lifecycle.runtime();
        let geometry = runtime.borrow().geometry_for(Some(&self.view_id));
        let mut accessibility = crate::AccessibilityTree::from_committed(
            self.lifecycle.semantics(),
            self.lifecycle.retained(),
            &geometry,
            true,
        );
        accessibility.apply_primitive_projections(
            self.primitives
                .accessibility_projections(self.lifecycle.retained(), cx),
        );
        let target = crate::automation::resolve_locator(&accessibility, locator)?;
        let target_node = self
            .lifecycle
            .retained()
            .node(target)
            .ok_or_else(|| crate::AutomationError::StaleTarget(target.get()))?;
        // An explicit payload reaches every handler; otherwise a handler
        // declared with its own value receives it, and the rest the node's.
        let explicit = payload.is_some();
        let payload = payload
            .or_else(|| target_node.node_payload(event).cloned())
            .unwrap_or(UiValue::Null);
        let native_target = target_node
            .primitive()
            .zip(target_node.key())
            .map(|(primitive, key)| (primitive.clone(), key.to_owned()));
        let steps = crate::automation::dispatch_plan(self.lifecycle.retained(), target, event)?;
        let mut response = crate::EventResponse::new();
        let mut invoked = 0usize;
        let mut visited = Vec::new();
        let mut stop_after: Option<(crate::NodeId, crate::EventPhase)> = None;
        for step in steps {
            if stop_after.is_some_and(|phase| phase != (step.node, step.phase)) {
                break;
            }
            if visited.last() != Some(&step.node) {
                visited.push(step.node);
            }
            let event_target = geometry.get(step.node).map(|geometry| geometry.visual);
            let step_payload = match &step.value {
                Some(value) if !explicit => value.clone(),
                _ => payload.clone(),
            };
            let current = match &step.handler {
                crate::UiEventHandler::Script(callback) => self.handle_node_event(
                    callback,
                    step_payload,
                    event_target,
                    crate::InvocationOrigin::Automation,
                    window,
                    cx,
                ),
                crate::UiEventHandler::Host(callback) => callback.invoke(step_payload, window, cx),
                crate::UiEventHandler::Native(handler) => self.handle_native_event(
                    handler,
                    event.to_owned(),
                    step_payload,
                    event_target,
                    window,
                    cx,
                ),
            };
            invoked = invoked.saturating_add(1);
            if let Some(error) = self.failure_since(serial) {
                return Err(crate::AutomationError::Command(error).into());
            }
            response.merge(current);
            match current.propagation() {
                crate::PropagationControl::StopImmediate => break,
                crate::PropagationControl::Stop => stop_after = Some((step.node, step.phase)),
                crate::PropagationControl::Continue => {}
            }
            if let Some(pointer_id) = automation_pointer_id(&payload) {
                match current.pointer_capture() {
                    crate::PointerCaptureDirective::Capture => {
                        runtime
                            .borrow()
                            .pointer_capture_for(Some(&self.view_id))
                            .capture(pointer_id, target);
                    }
                    crate::PointerCaptureDirective::Release => {
                        runtime
                            .borrow()
                            .pointer_capture_for(Some(&self.view_id))
                            .release(pointer_id);
                    }
                    crate::PointerCaptureDirective::None => {}
                }
            }
        }
        if invoked == 0
            && let Some(key) = event.strip_prefix("key:")
            && let Some((primitive, keyed)) = native_target
        {
            let instance = crate::PrimitiveInstanceId::new(primitive, keyed, target);
            if let Some(proposal) = self
                .primitives
                .perform_key(&instance, key)
                .map_err(|error| crate::AutomationError::Command(error.to_string()))?
            {
                visited.push(target);
                invoked = 1;
                let current = match proposal.handler {
                    Some(crate::UiEventHandler::Script(callback)) => self.handle_node_event(
                        &callback,
                        proposal.payload,
                        None,
                        crate::InvocationOrigin::Automation,
                        window,
                        cx,
                    ),
                    Some(crate::UiEventHandler::Host(callback)) => {
                        callback.invoke(proposal.payload, window, cx)
                    }
                    Some(crate::UiEventHandler::Native(handler)) => self.handle_native_event(
                        &handler,
                        proposal.event,
                        proposal.payload,
                        None,
                        window,
                        cx,
                    ),
                    None => crate::EventResponse::new().stop(),
                };
                if let Some(error) = self.failure_since(serial) {
                    return Err(crate::AutomationError::Command(error).into());
                }
                response.merge(current.stop());
            }
        }
        Ok(crate::AutomationResult::Dispatch {
            report: crate::AutomationDispatchReport {
                target: target.get(),
                visited: visited.into_iter().map(crate::NodeId::get).collect(),
                invoked,
                default_prevented: response.default_prevented(),
                stopped: response.stops_propagation(),
            },
        })
    }

    fn render_snapshot(&self, appearance: SystemAppearance) -> ScriptRenderSnapshot {
        let runtime = self.lifecycle.runtime();
        let mut runtime = runtime.borrow_mut();
        runtime.update_window_appearance(&self.window_id, appearance);
        let root = self.lifecycle.root_path();
        let theme = resolve_root_theme_from_runtime(
            &runtime,
            root,
            &self.window_id,
            appearance,
            &self.theme,
        );
        let local_themes = runtime
            .theme
            .as_ref()
            .map_or_default(|themes| themes.local_themes(appearance));
        let direction = runtime
            .locale
            .as_ref()
            .and_then(|locale| locale.direction(Some(&self.window_id), Some(root)).ok())
            .unwrap_or(TextDirection::LeftToRight);
        let locale = runtime
            .locale
            .as_ref()
            .and_then(|locale| locale.locale(Some(&self.window_id), Some(root)).ok())
            .unwrap_or("en")
            .to_owned();
        let number = runtime
            .locale
            .as_ref()
            .and_then(|locale| locale.number(Some(&self.window_id), Some(root)).ok())
            .cloned();
        let motion_domain = format!("window:{}/view:{}/root", self.window_id, self.view_id);
        ScriptRenderSnapshot {
            now: self
                .last_motion_sample
                .unwrap_or_else(|| runtime.clock.now()),
            clock: runtime.clock.clone(),
            motion_preference: runtime.motions.preference(),
            motion_quality: runtime.motions.quality(),
            assets: runtime.assets.clone(),
            theme,
            local_themes,
            motions: runtime.motion_values.clone(),
            number_motion: Rc::new(crate::number_motion::NumberMotionFrame::capture(
                &runtime.motion_values,
                &runtime.element_refs,
                root,
                &motion_domain,
            )),
            motion_ghosts: runtime
                .motion_ghosts
                .iter()
                .filter(|ghost| ghost.domain == motion_domain)
                .cloned()
                .collect(),
            signals: runtime.signals.clone(),
            geometry: runtime.geometry_for(Some(&self.view_id)),
            pointer_capture: runtime.pointer_capture_for(Some(&self.view_id)),
            virtual_requests: runtime.virtual_requests.clone(),
            direction,
            locale,
            number,
        }
    }

    fn prepare_host_render(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.prepare_render(window);
        // What the walks below derive (primitive mounts, the parent map,
        // focus and scroll handles, page focus) comes from the committed tree
        // and the registered primitives; when neither changed since the last
        // frame, that frame's result stands.
        let derived = DerivedKey {
            generation: self.lifecycle.generation(),
            revision: self.lifecycle.revision(),
            primitives: self.primitives.epoch(),
        };
        let walk = self.derived_key != Some(derived);
        if walk {
            self.retain_mounted_primitives();
        }
        self.host.interactions().set_retained_tree(
            &self.view_id,
            self.lifecycle.retained(),
            (derived.generation, derived.revision),
        );
        self.lifecycle
            .runtime()
            .borrow()
            .geometry_for(Some(&self.view_id))
            .begin_frame();
        self.text_selection.retain(self.lifecycle.retained());
        if walk {
            self.sync_focus_handles(window, cx);
            self.derived_key = Some(derived);
            self.render_statistics.tree_walks += 1;
        } else {
            #[cfg(debug_assertions)]
            self.debug_assert_walks_current();
        }
        self.process_element_commands(window, cx);
    }

    fn set_content_bounds(&mut self, bounds: Bounds<Pixels>, cx: &mut Context<Self>) {
        if self.content_bounds != Some(bounds) {
            self.content_bounds = Some(bounds);
            cx.notify();
        }
    }

    fn prepare_render(&mut self, window: &Window) {
        if !self.host.frame_active() {
            self.set_plain_failure(
                "embedded ScriptView must be rendered inside ScriptViewHost::container",
            );
        }
        self.sync_viewport_class(window);
        debug_assert!(self.engine.is_current(self.lifecycle.generation()));
        self.primitives.set_generation(self.lifecycle.generation());
    }

    /// Listens for focus entering and leaving each node with a `focus_within_change` handler,
    /// through the focus handle the renderer tracks on it. GPUI reports both after a frame,
    /// from the focus path of that frame, so focus inside the node's subtree counts whether or
    /// not the focused element has a handle of the view's own.
    fn sync_focus_within_listeners(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let watched = self
            .lifecycle
            .retained()
            .host_nodes()
            .into_iter()
            .filter(|node| !node.event_handlers("focus_within_change").is_empty())
            .map(crate::RetainedNode::id)
            .collect::<BTreeSet<_>>();
        self.focus_within_listeners
            .retain(|node, _| watched.contains(node));
        for node in watched {
            if self.focus_within_listeners.contains_key(&node) {
                continue;
            }
            let Some(handle) = self.focus_handles.get(&node).cloned() else {
                continue;
            };
            let focus_in = cx.on_focus_in(&handle, window, move |_, window, cx| {
                cx.defer_in(window, move |view, window, cx| {
                    view.dispatch_focus_within_change(node, true, window, cx);
                });
            });
            let focus_out = cx.on_focus_out(&handle, window, move |_, _, window, cx| {
                cx.defer_in(window, move |view, window, cx| {
                    view.dispatch_focus_within_change(node, false, window, cx);
                });
            });
            self.focus_within_listeners
                .insert(node, [focus_in, focus_out]);
        }
    }

    /// Runs the node's `focus_within_change` handlers; the listeners defer it past the frame
    /// that reported the change, since scripts never run inside a draw.
    fn dispatch_focus_within_change(
        &mut self,
        node: crate::NodeId,
        focused: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.get() != ScriptViewState::Active {
            return;
        }
        let Some(retained) = self.lifecycle.retained().node(node) else {
            return;
        };
        let value = retained.node_payload("focus_within_change").cloned();
        // A handler with a value, its own or the node's, receives `#{ focused, value }`; a
        // plain handler receives the bool, as with `hover_change`.
        let calls = retained
            .event_handlers("focus_within_change")
            .iter()
            .filter(|binding| binding.phase() == crate::EventPhase::Target)
            .map(|binding| {
                let payload =
                    binding
                        .value()
                        .or(value.as_ref())
                        .map_or(UiValue::Bool(focused), |value| {
                            UiValue::Map(BTreeMap::from([
                                ("focused".to_owned(), UiValue::Bool(focused)),
                                ("value".to_owned(), value.clone()),
                            ]))
                        });
                (binding.handler().clone(), payload)
            })
            .collect::<Vec<_>>();
        let target = self
            .lifecycle
            .runtime()
            .borrow()
            .geometry_for(Some(&self.view_id))
            .get(node)
            .map(|geometry| geometry.visual);
        for (handler, payload) in calls {
            let crate::UiEventHandler::Script(callback) = handler else {
                continue;
            };
            let origin = crate::InvocationOrigin::UserInput {
                event: "focus_within_change".to_owned(),
            };
            self.handle_node_event(&callback, payload, target, origin, window, cx);
        }
    }

    /// The focused retained node followed by its ancestors, for `group_focus`
    /// and `focus_within` styles.
    /// Whether focus styles paint, by the view's policy, unless a text field holds
    /// focus: its frame shows where typing goes.
    fn focus_indicators_shown(&self, focus_path: &[crate::NodeId]) -> bool {
        let by_policy = match self.focus_indicators {
            FocusIndicators::Always => true,
            FocusIndicators::Never => false,
            FocusIndicators::Navigation => self.navigating,
        };
        by_policy
            || focus_path.first().is_some_and(|focused| {
                self.lifecycle
                    .retained()
                    .node(*focused)
                    .and_then(crate::RetainedNode::primitive)
                    .is_some_and(|primitive| {
                        matches!(
                            primitive.as_str(),
                            "gpui_rhai.text_input" | "gpui_rhai.textarea"
                        )
                    })
            })
    }

    fn focus_path(&self, window: &Window) -> Vec<crate::NodeId> {
        let Some(focused) = self
            .focus_handles
            .iter()
            .find(|(_, handle)| handle.is_focused(window))
            .map(|(node, _)| *node)
        else {
            return Vec::new();
        };
        let mut path = vec![focused];
        let mut cursor = self
            .lifecycle
            .retained()
            .node(focused)
            .and_then(crate::RetainedNode::parent);
        while let Some(node) = cursor {
            path.push(node);
            cursor = self
                .lifecycle
                .retained()
                .node(node)
                .and_then(crate::RetainedNode::parent);
        }
        path
    }

    fn navigation_stacks(&self, window: &Window, cx: &App) -> Vec<crate::NavigationStackInfo> {
        if self.state.get() != ScriptViewState::Active {
            return Vec::new();
        }
        self.lifecycle
            .retained()
            .nodes()
            .filter_map(|node| {
                let UiValue::Integer(depth) = node
                    .attributes()
                    .get(crate::retained_page::NAVIGATION_DEPTH)?
                else {
                    return None;
                };
                if !self.lifecycle.retained().is_page_visible(node.id()) {
                    return None;
                }
                Some(crate::NavigationStackInfo {
                    view_id: self.view_id.clone(),
                    node: node.id(),
                    label: match node.attributes().get("label") {
                        Some(UiValue::String(label)) => label.clone(),
                        _ => String::new(),
                    },
                    depth: usize::try_from(*depth).ok()?,
                    can_pop: *depth > 1
                        && !node
                            .event_handlers(crate::retained_page::NAVIGATION_BACK)
                            .is_empty(),
                    focused: self
                        .focus_handles
                        .get(&node.id())
                        .is_some_and(|handle| handle.contains_focused(window, cx)),
                })
            })
            .collect()
    }

    fn propose_navigation_back(
        &mut self,
        source: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let target = self
            .navigation_stacks(window, cx)
            .into_iter()
            .filter(|stack| stack.focused && stack.can_pop)
            .max_by_key(|stack| retained_depth(self.lifecycle.retained(), stack.node));
        let Some(target) = target else {
            return false;
        };
        let handlers = self
            .lifecycle
            .retained()
            .node(target.node)
            .map_or_default(|node| {
                node.event_handlers(crate::retained_page::NAVIGATION_BACK)
                    .to_vec()
            });
        let payload = UiValue::Map(BTreeMap::from([
            (
                "depth".to_owned(),
                UiValue::Integer(i64::try_from(target.depth - 1).unwrap_or(1)),
            ),
            ("source".to_owned(), UiValue::String(source.to_owned())),
        ]));
        for binding in handlers {
            let response = match binding.handler() {
                crate::UiEventHandler::Script(callback) => self.handle_node_event(
                    callback,
                    payload.clone(),
                    None,
                    crate::InvocationOrigin::UserInput {
                        event: crate::retained_page::NAVIGATION_BACK.to_owned(),
                    },
                    window,
                    cx,
                ),
                crate::UiEventHandler::Host(callback) => {
                    callback.invoke(payload.clone(), window, cx)
                }
                crate::UiEventHandler::Native(handler) => self.handle_native_event(
                    handler,
                    crate::retained_page::NAVIGATION_BACK.to_owned(),
                    payload.clone(),
                    None,
                    window,
                    cx,
                ),
            };
            if response.propagation() == crate::PropagationControl::StopImmediate {
                break;
            }
        }
        true
    }

    #[allow(clippy::too_many_lines)]
    fn sync_retained_page_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let tree = self.lifecycle.retained();
        let pages = tree
            .host_nodes()
            .into_iter()
            .filter(|node| {
                node.attributes()
                    .contains_key(crate::retained_page::PAGE_VISIBLE)
            })
            .map(crate::RetainedNode::id)
            .collect::<BTreeSet<_>>();
        let visible = pages
            .iter()
            .copied()
            .filter(|node| tree.is_page_visible(*node))
            .collect::<BTreeSet<_>>();
        if visible != self.visible_pages {
            self.navigation_focus_epoch = self.navigation_focus_epoch.wrapping_add(1);
        }
        let focused = self
            .focus_handles
            .iter()
            .find(|(_, handle)| handle.is_focused(window))
            .map(|(node, handle)| (*node, handle.clone()));
        let mut hid_focus = false;
        let mut hidden_page = None;
        for page in self.visible_pages.difference(&visible) {
            if self
                .focus_handles
                .get(page)
                .is_some_and(|handle| handle.contains_focused(window, cx))
            {
                hid_focus = true;
                if tree.node(*page).is_some() {
                    hidden_page = Some(*page);
                }
                if pages.contains(page)
                    && let Some(focused) = focused.clone()
                {
                    self.page_focus.insert(*page, focused);
                }
            }
        }
        self.page_focus.retain(|page, _| pages.contains(page));
        let scopes = pages
            .iter()
            .filter_map(|page| {
                let mut cursor = tree.node(*page).and_then(crate::RetainedNode::parent);
                while let Some(node) = cursor {
                    let retained = tree.node(node)?;
                    if retained
                        .attributes()
                        .contains_key(crate::retained_page::NAVIGATION_DEPTH)
                    {
                        return Some((*page, node));
                    }
                    cursor = retained.parent();
                }
                None
            })
            .collect::<BTreeMap<_, _>>();
        let unfocused = window.focused(cx).is_none();
        let target = visible
            .difference(&self.visible_pages)
            .copied()
            .filter(|page| {
                let Some(scope) = scopes.get(page) else {
                    return false;
                };
                // Revealing an unchanged inner stack by switching a retained
                // tab must not steal the tab list's keyboard focus. Only a
                // new visit or a change within a previously visible stack does.
                !self.page_scopes.contains_key(page)
                    || self
                        .visible_pages
                        .iter()
                        .any(|previous| self.page_scopes.get(previous) == Some(scope))
            })
            .filter(|page| {
                // Mounting/revealing a stack is not permission to take focus
                // from a sidebar, another stack or another embedded view.
                unfocused
                    || scopes
                        .get(page)
                        .and_then(|scope| self.focus_handles.get(scope))
                        .is_some_and(|handle| handle.contains_focused(window, cx))
            })
            .max_by_key(|page| retained_depth(tree, *page));
        if hid_focus {
            self.host_focus.focus(window, cx);
        }
        if let Some(page) = target {
            let generation = self.lifecycle.generation();
            let epoch = self.navigation_focus_epoch;
            let focus_owner = window.focused(cx);
            let window_id = window.window_handle().window_id();
            // Wait until the new heading's handle has entered the real focus tree.
            cx.on_next_frame(window, move |view, window, cx| {
                let tree = view.lifecycle.retained();
                if view.state.get() != ScriptViewState::Active
                    || view.lifecycle.generation() != generation
                    || !tree.is_page_visible(page)
                    || view.navigation_focus_epoch != epoch
                    || window.window_handle().window_id() != window_id
                    || window.focused(cx) != focus_owner
                {
                    return;
                }
                let saved = view
                    .page_focus
                    .get(&page)
                    .filter(|(node, _)| {
                        tree.is_page_visible(*node) && retained_within(tree, *node, page)
                    })
                    .map(|(_, handle)| handle.clone());
                let heading = tree
                    .nodes()
                    .find(|node| {
                        retained_within(tree, node.id(), page)
                            && node.attributes().get("role")
                                == Some(&UiValue::String("heading".to_owned()))
                            && tree.is_page_visible(node.id())
                    })
                    .and_then(|node| view.focus_handles.get(&node.id()))
                    .cloned();
                if let Some(handle) = saved
                    .or(heading)
                    .or_else(|| view.focus_handles.get(&page).cloned())
                {
                    handle.focus(window, cx);
                }
            });
        } else if hid_focus {
            // A tab switch retains focus on its tab list, not in an invisible panel.
            if let Some(handle) = tree
                .nodes()
                .filter(|node| {
                    node.attributes().get("role") == Some(&UiValue::String("tablist".to_owned()))
                        && tree.is_page_visible(node.id())
                })
                .max_by_key(|node| {
                    hidden_page.map_or(0, |page| {
                        let mut ancestor = tree.node(page).and_then(crate::RetainedNode::parent);
                        while let Some(scope) = ancestor {
                            if retained_within(tree, node.id(), scope) {
                                return retained_depth(tree, scope);
                            }
                            ancestor = tree.node(scope).and_then(crate::RetainedNode::parent);
                        }
                        0
                    })
                })
                .and_then(|node| self.focus_handles.get(&node.id()))
            {
                handle.focus(window, cx);
            }
        }
        self.visible_pages = visible;
        self.page_scopes = scopes;
    }

    /// The nodes that get a focus handle.
    fn focusable_nodes(&self) -> BTreeSet<crate::NodeId> {
        self.lifecycle
            .retained()
            .host_nodes()
            .into_iter()
            // An overlay's handle is its panel's: the view owns it so the panel
            // holding focus is part of the focus path seen by `group_focus`.
            .filter(|node| {
                node.element_ref().is_some()
                    || node.focus_styled()
                    || !node.event_handlers("click").is_empty()
                    || node.attributes().get("tab_stop") == Some(&UiValue::Bool(true))
                    || node
                        .attributes()
                        .contains_key(crate::retained_page::PAGE_VISIBLE)
                    || node
                        .attributes()
                        .contains_key(crate::retained_page::NAVIGATION_DEPTH)
                    || node.attributes().get("role") == Some(&UiValue::String("heading".to_owned()))
                    || node
                        .primitive()
                        .is_some_and(|primitive| self.primitives.uses_primary_focus(primitive))
                    || node.kind() == crate::UiNodeKindTag::Overlay
                    || !node.event_handlers("focus_within_change").is_empty()
            })
            .map(crate::RetainedNode::id)
            .collect()
    }

    /// The nodes that get a scroll handle.
    fn scrollable_nodes(&self) -> BTreeSet<crate::NodeId> {
        self.lifecycle
            .retained()
            .host_nodes()
            .into_iter()
            .filter(|node| node.scrollable())
            .map(crate::RetainedNode::id)
            .collect()
    }

    /// In debug builds, a frame that kept the last frame's walks checks they
    /// still describe the committed tree.
    #[cfg(debug_assertions)]
    fn debug_assert_walks_current(&self) {
        debug_assert!(
            self.focus_handles
                .keys()
                .copied()
                .eq(self.focusable_nodes()),
            "focus handles fell behind the committed tree"
        );
        debug_assert!(
            self.scroll_handles
                .keys()
                .copied()
                .eq(self.scrollable_nodes()),
            "scroll handles fell behind the committed tree"
        );
    }

    fn sync_focus_handles(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_retained_page_focus(window, cx);
        let active = self.focusable_nodes();
        self.focus_handles.retain(|node, _| active.contains(node));
        for node in active {
            self.focus_handles
                .entry(node)
                .or_insert_with(|| cx.focus_handle());
        }
        self.sync_focus_within_listeners(window, cx);
        let scrollable = self.scrollable_nodes();
        self.scroll_handles
            .retain(|node, _| scrollable.contains(node));
        for node in scrollable {
            self.scroll_handles.entry(node).or_default();
        }
        let anchors = self
            .lifecycle
            .retained()
            .host_nodes()
            .into_iter()
            .filter(|node| node.element_ref().is_some())
            .filter_map(|node| {
                nearest_scroll_ancestor(self.lifecycle.retained(), node.id())
                    .map(|ancestor| (node.id(), ancestor))
            })
            .collect::<BTreeMap<_, _>>();
        self.scroll_anchors
            .retain(|node, _| anchors.contains_key(node));
        for (node, ancestor) in anchors {
            if let Some(handle) = self.scroll_handles.get(&ancestor) {
                self.scroll_anchors
                    .entry(node)
                    .or_insert_with(|| ScrollAnchor::for_handle(handle.clone()));
            }
        }
    }

    fn process_element_commands(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let commands = self
            .lifecycle
            .runtime()
            .borrow_mut()
            .take_window_element_commands(&self.window_id);
        let mut deferred = Vec::new();
        for command in commands {
            match command {
                crate::element_ref::ElementCommand::CopyText { text, .. } => {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
                }
                crate::element_ref::ElementCommand::ScrollCollectionBy { id, distance, .. } => {
                    self.lifecycle
                        .runtime()
                        .borrow()
                        .virtual_requests
                        .queue_scroll(
                            id,
                            crate::virtual_list::CollectionScrollCommand::By(distance),
                        );
                    cx.notify();
                }
                crate::element_ref::ElementCommand::ScrollCollectionToKey { id, item, .. } => {
                    self.lifecycle
                        .runtime()
                        .borrow()
                        .virtual_requests
                        .queue_scroll(id, crate::virtual_list::CollectionScrollCommand::Key(item));
                    cx.notify();
                }
                crate::element_ref::ElementCommand::ScrollCollection { id, end, .. } => {
                    self.lifecycle
                        .runtime()
                        .borrow()
                        .virtual_requests
                        .queue_scroll(
                            id,
                            if end {
                                crate::virtual_list::CollectionScrollCommand::End
                            } else {
                                crate::virtual_list::CollectionScrollCommand::Start
                            },
                        );
                    cx.notify();
                }
                crate::element_ref::ElementCommand::Focus { node, .. } => {
                    if !self.try_focus_exact_element(node, window, cx) {
                        deferred.push(command);
                    }
                }
                crate::element_ref::ElementCommand::FocusDescendant {
                    scope,
                    prefer_invalid,
                    ..
                } => {
                    let tree = self.lifecycle.retained();
                    let eligible = self.focusable_nodes();
                    if let Some(node) = scoped_focus_target(tree, scope, prefer_invalid, &eligible)
                    {
                        if let Some(handle) = self.focus_handles.get(&node) {
                            self.navigation_focus_epoch =
                                self.navigation_focus_epoch.wrapping_add(1);
                            handle.focus(window, cx);
                        } else {
                            // A new pane can be committed before its focus handles
                            // have been synchronized. Never choose another scope.
                            deferred.push(command);
                        }
                    }
                }
                crate::element_ref::ElementCommand::ScrollTo { node, x, y, .. } => {
                    if let Some(handle) = self.scroll_handles.get(&node) {
                        handle.set_offset(gpui::point(pixel_from_f64(-x), pixel_from_f64(-y)));
                    } else {
                        self.set_plain_failure(format!(
                            "retained node {node} is not a scroll container or has been unmounted"
                        ));
                    }
                }
                crate::element_ref::ElementCommand::ScrollIntoView { node, .. } => {
                    if !self.try_reveal_element(node, window, cx) {
                        deferred.push(command);
                    }
                }
            }
        }
        if !deferred.is_empty() {
            self.lifecycle
                .runtime()
                .borrow_mut()
                .requeue_element_commands(deferred);
            cx.notify();
        }
    }

    /// False retains the exact command until its native handle is installed.
    fn try_focus_exact_element(
        &mut self,
        node: crate::NodeId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let tree = self.lifecycle.retained();
        if tree.node(node).is_none() || !tree.is_page_visible(node) {
            return true;
        }
        if let Some(handle) = self.focus_handles.get(&node) {
            self.navigation_focus_epoch = self.navigation_focus_epoch.wrapping_add(1);
            handle.focus(window, cx);
        } else if self.focusable_nodes().contains(&node) {
            // The branch committed before the next native tree walk.
            return false;
        } else {
            self.set_plain_failure(format!(
                "retained node {node} is not focusable or has been unmounted"
            ));
        }
        true
    }

    /// False leaves a reveal queued until the next frame can register its anchor.
    fn try_reveal_element(
        &mut self,
        node: crate::NodeId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let retained = self.lifecycle.retained();
        let ancestor = nearest_scroll_ancestor(retained, node);
        let handle = ancestor.and_then(|ancestor| self.scroll_handles.get(&ancestor));
        // Direct children can request their minimal reveal before their first
        // prepaint; deeper descendants use the actual registered anchor.
        let child_index = ancestor.and_then(|ancestor| {
            retained
                .node(ancestor)?
                .children()
                .position(|link| link.node() == node)
        });
        if let (Some(handle), Some(index)) = (handle, child_index) {
            handle.scroll_to_item(index);
            cx.notify();
        } else if let Some(anchor) = self.scroll_anchors.get(&node) {
            anchor.scroll_to(window, cx);
        } else if retained.node(node).is_some() && ancestor.is_some() {
            return false;
        }
        // A mounted target in a standalone layout may have no viewport to
        // scroll. Revealing it is a no-op, not a failure of the focus action.
        true
    }

    fn retain_mounted_primitives(&mut self) {
        if !self.lifecycle.retained().is_empty()
            && let Err(error) = self.primitives.retain_tree(self.lifecycle.retained())
        {
            self.set_plain_failure(error.to_string());
        }
    }

    fn sync_viewport_class(&mut self, window: &Window) {
        let width = self.content_bounds.map_or_else(
            || f64::from(window.viewport_size().width),
            |bounds| f64::from(bounds.size.width),
        );
        let needs_update = self
            .lifecycle
            .runtime()
            .borrow()
            .responsive
            .would_update_window(&self.window_id, width);
        match needs_update {
            Ok(false) => return,
            Err(error) => {
                self.set_plain_failure(error.to_string());
                return;
            }
            Ok(true) => {}
        }
        let result = self.run_script_transaction(|view| {
            let runtime = view.lifecycle.runtime();
            let changed = {
                let mut runtime = runtime.borrow_mut();
                let changed = runtime
                    .responsive
                    .update_window(&view.window_id, width)
                    .map_err(|error| error.to_string())?;
                if changed {
                    let invalidated = runtime
                        .environment_dependencies
                        .invalidate_viewport(&view.window_id);
                    runtime.mark_dirty(invalidated);
                }
                changed
            };
            if changed {
                let result = view.lifecycle.render_dirty(&mut view.engine);
                result.map_err(|error| view.lifecycle_failure(&error, None))?;
            }
            Ok(())
        });
        if let Err(error) = result {
            self.set_failure(error);
        }
    }

    fn dispatch_key_binding(
        &mut self,
        action: &DispatchScriptAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let result = ActionId::parse(&action.id).and_then(|id| {
            self.lifecycle
                .runtime()
                .borrow()
                .actions
                .dispatch(&id, UiValue::Null)
        });
        match result {
            Ok(invocation) => {
                if let Ok(mut runtime) = self.lifecycle.runtime().try_borrow_mut() {
                    runtime.traces.push(
                        crate::RuntimeTraceKind::Action,
                        self.lifecycle.root_path().to_string(),
                        format!("key binding {}", action.id),
                        None,
                        false,
                    );
                }
                // A Host key binding is user input.
                self.handle_node_event(
                    &invocation.callback,
                    invocation.payload,
                    None,
                    crate::InvocationOrigin::UserInput {
                        event: "action".to_owned(),
                    },
                    window,
                    cx,
                );
            }
            Err(error) => {
                self.set_plain_failure(error.to_string());
                cx.notify();
            }
        }
    }

    fn copy_selected_text(&mut self, _: &CopySelectedText, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.text_selection.selected_text(self.lifecycle.retained()) {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
            cx.stop_propagation();
        } else {
            cx.propagate();
        }
    }

    fn invoke_pending_effects(&mut self) -> Result<bool, ScriptFailure> {
        let mut processed = 0usize;
        loop {
            let (actions, events) = {
                let runtime = self.lifecycle.runtime();
                let mut runtime = runtime.borrow_mut();
                runtime.drain_window_dispatch(self.lifecycle.root_path())
            };
            if actions.is_empty() && events.is_empty() {
                return Ok(processed > 0);
            }
            // Each runs with the origin it was queued under: the delivery,
            // timer or effect that queued it has returned by now.
            for action in actions {
                processed = processed.saturating_add(1);
                if processed > crate::effect::EFFECT_TRANSITION_CALLBACK_BUDGET {
                    self.lifecycle
                        .reject_semantic_dispatch_budget(&action.origin, action.owner.as_ref())
                        .map_err(|error| self.lifecycle_failure(&error, None))?;
                    return Err(ScriptFailure::plain(
                        "semantic event/action dispatch exceeded the 64-callback budget",
                    ));
                }
                let component = action.callback.component().cloned();
                let result = self
                    .lifecycle
                    .invoke_action_transactional(&self.engine, action);
                let _ =
                    result.map_err(|error| self.lifecycle_failure(&error, component.as_ref()))?;
            }
            for event in events {
                processed = processed.saturating_add(1);
                if processed > crate::effect::EFFECT_TRANSITION_CALLBACK_BUDGET {
                    self.lifecycle
                        .reject_semantic_dispatch_budget(&event.origin, event.owner.as_ref())
                        .map_err(|error| self.lifecycle_failure(&error, None))?;
                    return Err(ScriptFailure::plain(
                        "semantic event/action dispatch exceeded the 64-callback budget",
                    ));
                }
                let component = event.target.clone();
                let result = self
                    .lifecycle
                    .invoke_component_event_transactional(&self.engine, event);
                let _ = result.map_err(|error| self.lifecycle_failure(&error, Some(&component)))?;
            }
        }
    }

    fn invoke_motion_timeline_callback(
        &mut self,
        event: crate::MotionTimelineEvent,
    ) -> Result<bool, ScriptFailure> {
        let Some(callback) = event.callback else {
            return Ok(false);
        };
        if callback.generation() != self.lifecycle.generation()
            || callback
                .component()
                .zip(callback.incarnation())
                .is_some_and(|(component, incarnation)| {
                    self.lifecycle
                        .runtime()
                        .borrow()
                        .component_incarnation(component)
                        != Some(incarnation)
                })
        {
            return Ok(false);
        }
        let component = callback.component().cloned();
        let previous_origin = self
            .lifecycle
            .runtime()
            .borrow_mut()
            .replace_origin(crate::InvocationOrigin::Effect);
        let payload = UiValue::Map(BTreeMap::from([
            (
                "name".to_owned(),
                UiValue::String(event.handle.name().to_owned()),
            ),
            (
                "kind".to_owned(),
                UiValue::String(
                    match event.kind {
                        crate::MotionTimelineEventKind::Complete => "complete",
                        crate::MotionTimelineEventKind::Cancel => "cancel",
                    }
                    .to_owned(),
                ),
            ),
        ]));
        let result = self
            .lifecycle
            .invoke_callback(&self.engine, &callback, payload);
        self.lifecycle
            .runtime()
            .borrow_mut()
            .replace_origin(previous_origin);
        let _ = result.map_err(|error| self.lifecycle_failure(&error, component.as_ref()))?;
        Ok(true)
    }

    #[cfg(feature = "dev-reload")]
    fn inspector_element(
        &self,
        runtime: &Rc<RefCell<UiRuntimeState>>,
        theme: &ThemeVariant,
    ) -> Option<gpui::AnyElement> {
        (self.development && self.inspector_open).then(|| {
            let components = self.engine.component_exports().unwrap_or_default();
            let runtime = runtime.borrow();
            let snapshot = crate::InspectorSnapshot::capture_for_view(
                self.lifecycle.root(),
                &runtime,
                theme,
                &components,
                self.timings.clone(),
                Some(&self.view_id),
            );
            crate::devtools::inspector_element(&snapshot)
        })
    }

    fn should_close(&mut self, cx: &mut Context<Self>) -> bool {
        if self.state.get() == ScriptViewState::Disposed {
            return true;
        }
        if self.state.get() == ScriptViewState::Suspended {
            self.release_view();
            return true;
        }
        let forced = self
            .native_windows
            .borrow_mut()
            .force_close
            .remove(&self.window_id);
        if forced {
            self.release_view();
            return true;
        }
        let handler = self
            .lifecycle
            .runtime()
            .borrow()
            .windows
            .close_handler(&self.window_id);
        let Some(handler) = handler else {
            self.release_view();
            return true;
        };
        let component = handler.component().cloned();
        // Closing a window is user input.
        let previous_origin = self.lifecycle.runtime().borrow_mut().replace_origin(
            crate::InvocationOrigin::UserInput {
                event: "window_close".to_owned(),
            },
        );
        let result = self.run_script_transaction(|view| {
            let result = view
                .lifecycle
                .invoke_callback(&view.engine, &handler, UiValue::Null);
            let _ = result.map_err(|error| view.lifecycle_failure(&error, component.as_ref()))?;
            view.invoke_pending_effects()?;
            let result = view.lifecycle.render_dirty(&mut view.engine);
            result.map_err(|error| view.lifecycle_failure(&error, None))?;
            Ok(())
        });
        self.lifecycle
            .runtime()
            .borrow_mut()
            .replace_origin(previous_origin);
        match result {
            Ok(()) => {
                self.process_window_commands(cx);
                cx.notify();
                false
            }
            Err(error) => {
                self.set_failure(error);
                self.release_view();
                true
            }
        }
    }

    fn suspend_view(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<bool, ScriptViewError> {
        let _signal_access = self.direct_signal_access_guard();
        if let Err(error) = self.primitives.suspend_mounted(cx) {
            let rollback = self.restore_native_active(cx).err();
            let message = native_lifecycle_error("suspend", &error, rollback.as_ref());
            if rollback.is_some() {
                self.quiesce_host_view(window, cx);
                let message = self.fault_native_lifecycle(message, cx);
                return Err(ScriptViewError::Suspend(message));
            }
            self.set_plain_failure(message.clone());
            return Err(ScriptViewError::Suspend(message));
        }
        let changed = match self.lifecycle.suspend(&mut self.engine) {
            Ok(changed) => changed,
            Err(error) => {
                let rollback = self.restore_native_active(cx).err();
                let rollback_failed = rollback.is_some();
                let message = rollback.as_ref().map_or_else(
                    || error.to_string(),
                    |rollback| format!("{error}; native rollback failed: {rollback}"),
                );
                if rollback_failed {
                    self.quiesce_host_view(window, cx);
                    let message = self.fault_native_lifecycle(message, cx);
                    return Err(ScriptViewError::Suspend(message));
                }
                self.set_plain_failure(message);
                return Err(error.into());
            }
        };
        if !changed {
            if let Err(error) = self.restore_native_active(cx) {
                let message = self.fault_native_lifecycle(error.to_string(), cx);
                return Err(ScriptViewError::Suspend(message));
            }
            return Ok(false);
        }
        self.quiesce_host_view(window, cx);
        self.navigation_focus_epoch = self.navigation_focus_epoch.wrapping_add(1);
        self.state.set(ScriptViewState::Suspended);
        Ok(true)
    }

    fn quiesce_host_view(&self, window: &mut Window, cx: &mut App) {
        let _signal_access = self.direct_signal_access_guard();
        self.host
            .quiesce_view(&self.view_id, &self.host_focus, window, cx);
    }

    fn cancel_view_interaction(&self, window: &mut Window, cx: &mut App) -> bool {
        let _signal_access = self.direct_signal_access_guard();
        self.host
            .interactions()
            .cancel_view(&self.view_id, window, cx)
    }

    fn active_interaction_contracts(&self) -> Result<InteractionContractSnapshots, ScriptFailure> {
        let owners = self.host.interactions().active_owners(&self.view_id);
        if owners.is_empty() {
            return Ok(BTreeMap::new());
        }
        let runtime = self.lifecycle.runtime();
        let runtime = runtime
            .try_borrow()
            .map_err(|_| ScriptFailure::plain("UI runtime state is already borrowed"))?;
        let direction = self.interaction_text_direction(&runtime);
        Ok(owners
            .into_iter()
            .map(|owner| {
                let contract = crate::interaction::InteractionContract::capture(
                    &owner,
                    self.lifecycle.retained(),
                    &runtime,
                    self.lifecycle.generation(),
                    direction,
                );
                (owner, contract)
            })
            .collect())
    }

    fn invalidate_changed_interaction_contracts(&mut self, previous: InteractionContractSnapshots) {
        if previous.is_empty() {
            return;
        }
        let runtime = self.lifecycle.runtime();
        let runtime = runtime.borrow();
        let direction = self.interaction_text_direction(&runtime);
        for (owner, previous) in previous {
            let current = crate::interaction::InteractionContract::capture(
                &owner,
                self.lifecycle.retained(),
                &runtime,
                self.lifecycle.generation(),
                direction,
            );
            if previous != current {
                self.pending_interaction_cancels.insert(owner);
            }
        }
    }

    fn interaction_text_direction(&self, runtime: &UiRuntimeState) -> TextDirection {
        runtime
            .locale
            .as_ref()
            .and_then(|locale| {
                locale
                    .direction(Some(&self.window_id), Some(self.lifecycle.root_path()))
                    .ok()
            })
            .unwrap_or(TextDirection::LeftToRight)
    }

    fn consume_pending_interaction_cancel(&mut self, window: &mut Window, cx: &mut App) {
        let owners = std::mem::take(&mut self.pending_interaction_cancels);
        if !owners.is_empty() {
            let _signal_access = self.direct_signal_access_guard();
            let interactions = self.host.interactions();
            for owner in owners {
                interactions.cancel_owner(&owner, window, cx);
            }
        }
    }

    fn direct_signal_access_guard(&self) -> DirectSignalAccessGuard {
        let previous = self.direct_signal_access.replace(true);
        DirectSignalAccessGuard {
            flag: Rc::clone(&self.direct_signal_access),
            previous,
        }
    }

    #[allow(clippy::too_many_lines)]
    fn resume_view(&mut self, cx: &mut Context<Self>) -> Result<bool, ScriptViewError> {
        if self.state.get() == ScriptViewState::Active {
            return Ok(false);
        }
        let _signal_access = self.direct_signal_access_guard();
        #[cfg(feature = "dev-reload")]
        let pending_reload_error = self.apply_pending_reload_on_resume();
        #[cfg(not(feature = "dev-reload"))]
        let pending_reload_error: Option<ScriptFailure> = None;
        self.collect_suspended_deliveries()?;
        let program = self.factory.program();
        let migrating = program.compiled.generation() != self.lifecycle.generation();
        let previous_exports = migrating
            .then(|| self.engine.component_exports())
            .transpose()
            .map_err(|error| ScriptViewError::Resume(error.to_string()))?;
        let previous_renderers = migrating
            .then(|| self.engine.component_renderer_snapshot())
            .transpose()
            .map_err(|error| ScriptViewError::Resume(error.to_string()))?;
        if migrating {
            self.engine
                .restore_component_exports(program.component_exports.clone())
                .map_err(|error| ScriptViewError::Resume(error.to_string()))?;
            if let Err(error) = self
                .engine
                .restore_component_renderers(program.component_renderers.clone())
            {
                if let Some(previous_exports) = previous_exports.clone() {
                    let _ = self.engine.restore_component_exports(previous_exports);
                }
                return Err(ScriptViewError::Resume(error.to_string()));
            }
        }
        self.prepare_native_resume(cx)?;
        let result = self.run_script_transaction(|view| {
            if migrating {
                view.lifecycle
                    .runtime()
                    .borrow_mut()
                    .discard_component_async_before_generation(
                        view.lifecycle.root_path(),
                        program.compiled.generation(),
                    );
                let result = view.lifecycle.resume_reload(
                    &mut view.engine,
                    program.compiled,
                    &program.state_schema,
                );
                result
                    .map(|_| true)
                    .map_err(|error| view.lifecycle_failure(&error, None))?;
                return Ok(true);
            }
            let pending = view
                .lifecycle
                .runtime()
                .borrow_mut()
                .take_window_async(&view.window_id, view.lifecycle.root_path());
            for delivery in pending {
                let component = delivery
                    .callback
                    .component()
                    .cloned()
                    .or_else(|| delivery.scope.component().cloned());
                let result = view.lifecycle.invoke_async_delivery(&view.engine, delivery);
                let _ =
                    result.map_err(|error| view.lifecycle_failure(&error, component.as_ref()))?;
            }
            view.invoke_pending_effects()?;
            let result = view.lifecycle.resume(&mut view.engine);
            result.map_err(|error| view.lifecycle_failure(&error, None))
        });
        match result {
            Ok(changed) => {
                if let Err(error) = self.primitives.commit_resume_mounted(cx) {
                    let rollback = self.primitives.suspend_mounted(cx).err();
                    let message =
                        native_lifecycle_error("commit resume", &error, rollback.as_ref());
                    let message = self.fault_native_lifecycle(message, cx);
                    return Err(ScriptViewError::Resume(message));
                }
                self.state.set(ScriptViewState::Active);
                self.activity_wake.notify();
                if let Some(error) = pending_reload_error {
                    self.set_failure(error);
                } else if migrating {
                    // The reload deferred while suspended rendered.
                    self.clear_failure();
                }
                self.collect_timings();
                cx.notify();
                Ok(changed)
            }
            Err(error) => {
                let native_rollback = self.primitives.suspend_mounted(cx).err();
                if let Some(previous_exports) = previous_exports {
                    let _ = self.engine.restore_component_exports(previous_exports);
                }
                if let Some(previous_renderers) = previous_renderers {
                    let _ = self.engine.restore_component_renderers(previous_renderers);
                }
                let public_error = error.clone().into_view_error();
                if let Some(native_rollback) = native_rollback {
                    let message = format!(
                        "{public_error}; native suspend compensation failed: {native_rollback}"
                    );
                    let message = self.fault_native_lifecycle(message, cx);
                    Err(ScriptViewError::Resume(message))
                } else {
                    self.set_failure(error);
                    Err(public_error)
                }
            }
        }
    }

    fn prepare_native_resume(&mut self, cx: &mut Context<Self>) -> Result<(), ScriptViewError> {
        if let Err(error) = self.primitives.resume_mounted(cx) {
            let rollback = self.primitives.suspend_mounted(cx).err();
            let message = native_lifecycle_error("resume", &error, rollback.as_ref());
            if rollback.is_some() {
                let message = self.fault_native_lifecycle(message, cx);
                return Err(ScriptViewError::Resume(message));
            }
            self.set_plain_failure(message.clone());
            return Err(ScriptViewError::Resume(message));
        }
        Ok(())
    }

    fn restore_native_active(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Result<(), crate::PrimitiveError> {
        self.primitives.resume_mounted(cx)?;
        self.primitives.commit_resume_mounted(cx)
    }

    fn fault_native_lifecycle(&mut self, message: String, cx: &mut Context<Self>) -> String {
        self.set_plain_failure(message.clone());
        self.release_view();
        cx.notify();
        message
    }

    fn collect_suspended_deliveries(&mut self) -> Result<(), ScriptViewError> {
        let generation = self.lifecycle.generation();
        let runtime = self.lifecycle.runtime();
        let mut runtime = runtime.borrow_mut();
        let capacity = runtime.suspended_delivery_capacity_remaining();
        let mut deliveries = runtime.tasks.drain_up_to(generation, capacity);
        let remaining = capacity.saturating_sub(deliveries.len());
        deliveries.extend(runtime.subscriptions.drain_up_to(generation, remaining));
        runtime.trace_subscription_closures();
        runtime.queue_suspended_async(deliveries)?;
        Ok(())
    }

    fn release_view(&mut self) {
        if self.state.get() == ScriptViewState::Disposed {
            return;
        }
        self.presentation_diagnostics.clear();
        self.window_appearance.take();
        if let Err(error) = self.primitives.retain_mounted(&BTreeSet::new()) {
            self.set_plain_failure(error.to_string());
        }
        let _ = self.lifecycle.dispose(&mut self.engine);
        let root = self.lifecycle.root_path().clone();
        let _ = self
            .lifecycle
            .runtime()
            .borrow_mut()
            .release_window(&self.window_id, &root);
        self.lifecycle
            .runtime()
            .borrow_mut()
            .remove_presentation(&self.view_id);
        let mut native = self.native_windows.borrow_mut();
        if native
            .handles
            .get(&self.window_id)
            .is_some_and(|registration| registration.authority.lease.ptr_eq(&self.mount_lease))
        {
            native.handles.remove(&self.window_id);
            native.force_close.remove(&self.window_id);
        }
        drop(native);
        self.host.unregister_view(&self.view_id, &self.mount_lease);
        self.state.set(ScriptViewState::Disposed);
        self.activity_wake.notify();
    }

    fn process_window_commands(&mut self, cx: &mut Context<Self>) {
        let commands = self
            .lifecycle
            .runtime()
            .borrow_mut()
            .windows
            .drain_commands();
        let runtime = self.lifecycle.runtime();
        for queued in commands {
            if !window_command_is_current(&queued, &runtime.borrow().windows, cx) {
                runtime.borrow_mut().windows.cancel_open(&queued);
                continue;
            }
            let closing = matches!(queued.command(), WindowCommand::Close(_));
            let result = match queued.command().clone() {
                WindowCommand::Open(spec) => {
                    open_secondary_window(&spec, &self.factory, &self.native_windows, cx)
                }
                WindowCommand::Focus(id) | WindowCommand::Close(id) => {
                    let registration = self
                        .native_windows
                        .borrow()
                        .handles
                        .get(&id)
                        .cloned()
                        .filter(|registration| {
                            registration.authority.is_current(cx)
                                && queued.target_binding().is_some_and(|target| {
                                    target.window == registration.handle.window_id()
                                        && target.lease.ptr_eq(&registration.authority.lease)
                                })
                        });
                    registration.map_or_else(
                        || {
                            Err(ScriptFailure::plain(format!(
                                "native window `{id}` is unavailable"
                            )))
                        },
                        |registration| {
                            let handle = registration.handle;
                            let target_authority = registration.authority;
                            // A script commonly focuses/closes from an event
                            // dispatched by the same window. Updating that window
                            // recursively fails in GPUI with `window not found`, so
                            // apply it after the current entity update unwinds.
                            let view = cx.weak_entity();
                            let native_windows = Rc::clone(&self.native_windows);
                            let runtime = Rc::clone(&runtime);
                            let close_id = id.clone();
                            cx.defer(move |cx| {
                                // Authority may be revoked between queueing and
                                // execution. Do not let a disposed owner operate
                                // on its replacement or leave a stale close bypass.
                                if !window_command_is_current(
                                    &queued,
                                    &runtime.borrow().windows,
                                    cx,
                                ) || !target_authority.is_current(cx)
                                    || native_windows.borrow().handles.get(&close_id).is_none_or(
                                        |current| current.handle.window_id() != handle.window_id(),
                                    )
                                {
                                    return;
                                }
                                if closing {
                                    native_windows
                                        .borrow_mut()
                                        .force_close
                                        .insert(close_id.clone());
                                }
                                if let Err(error) = handle.update(cx, |_, window, _| {
                                    if closing {
                                        window.remove_window();
                                    } else {
                                        window.activate_window();
                                    }
                                }) {
                                    native_windows.borrow_mut().force_close.remove(&close_id);
                                    let message = error.to_string();
                                    let _ = view.update(cx, |view, cx| {
                                        view.set_plain_failure(message);
                                        cx.notify();
                                    });
                                }
                            });
                            Ok(())
                        },
                    )
                }
            };
            if let Err(error) = result {
                self.set_failure(error);
            }
        }
    }

    #[cfg(feature = "dev-reload")]
    fn toggle_inspector(&mut self, _: &ToggleInspector, _: &mut Window, cx: &mut Context<Self>) {
        if self.development {
            self.inspector_open = !self.inspector_open;
            cx.notify();
        }
    }

    fn handle_node_event(
        &mut self,
        callback: &ScriptCallback,
        payload: UiValue,
        event_target: Option<crate::GeometryBounds>,
        origin: crate::InvocationOrigin,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> crate::EventResponse {
        if self.state.get() != ScriptViewState::Active {
            return crate::EventResponse::new().stop();
        }
        // Input modality changes can queue a hover leave from the same
        // frame whose key handler unmounts that node (e.g. closing a popover).
        // The owner has already been cleaned up; this is not a failed event.
        let hover_leave = matches!(
            &origin,
            crate::InvocationOrigin::UserInput { event } if event == "hover_change"
        ) && match &payload {
            UiValue::Bool(hovered) => !hovered,
            UiValue::Map(fields) => fields.get("hovered") == Some(&UiValue::Bool(false)),
            _ => false,
        };
        if hover_leave
            && matches!(
                self.lifecycle.validate_callback_owner(callback),
                Err(crate::LifecycleError::Runtime(
                    RuntimeError::StaleComponentCallback { .. }
                ))
            )
        {
            return crate::EventResponse::new();
        }
        if let Ok(mut runtime) = self.lifecycle.runtime().try_borrow_mut() {
            runtime.traces.push(
                crate::RuntimeTraceKind::Event,
                "/App[root]",
                format!("callback {}", callback.name()),
                None,
                true,
            );
        }
        let previous_origin = self.lifecycle.runtime().borrow_mut().replace_origin(origin);
        let callback_result = self.run_script_transaction(|view| {
            let result = view.lifecycle.invoke_callback_with_event_target(
                &view.engine,
                callback,
                payload,
                event_target,
            );
            let value =
                result.map_err(|error| view.lifecycle_failure(&error, callback.component()))?;
            view.invoke_pending_effects()?;
            let result = view.lifecycle.render_dirty(&mut view.engine);
            let rendered = result.map_err(|error| view.lifecycle_failure(&error, None))?;
            Ok((value, rendered))
        });
        self.lifecycle
            .runtime()
            .borrow_mut()
            .replace_origin(previous_origin);
        let response = callback_result.as_ref().map_or_else(
            |_| crate::EventResponse::new().stop(),
            |(value, _)| event_response_from_dynamic(value),
        );
        let succeeded = callback_result.is_ok();
        if let Err(error) = callback_result {
            self.set_failure(error);
        }
        self.process_window_commands(cx);
        self.process_element_commands(window, cx);
        self.consume_pending_interaction_cancel(window, cx);
        self.collect_timings();
        cx.notify();
        if succeeded {
            response
        } else {
            crate::EventResponse::new().stop()
        }
    }

    fn handle_native_event(
        &mut self,
        handler: &crate::NativeHandlerRef,
        event: String,
        payload: UiValue,
        event_target: Option<crate::GeometryBounds>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> crate::EventResponse {
        if self.state.get() != ScriptViewState::Active {
            return crate::EventResponse::new().stop();
        }
        let registry = self.engine.native_handler_registry();
        let result = self.run_script_transaction(|view| {
            let response = {
                let runtime = view.lifecycle.runtime();
                let mut runtime = runtime
                    .try_borrow_mut()
                    .map_err(|_| "UI runtime state is already borrowed".to_owned())?;
                registry
                    .invoke(
                        handler,
                        crate::NativeEvent {
                            name: event,
                            payload,
                            target: event_target,
                        },
                        &mut runtime,
                        window,
                        cx,
                    )
                    .map_err(|error| error.to_string())?
            };
            view.invoke_pending_effects()?;
            let result = view.lifecycle.render_dirty(&mut view.engine);
            let rendered = result.map_err(|error| view.lifecycle_failure(&error, None))?;
            Ok((response, rendered))
        });
        match result {
            Ok((response, _)) => {
                self.process_window_commands(cx);
                self.process_element_commands(window, cx);
                self.consume_pending_interaction_cancel(window, cx);
                self.collect_timings();
                cx.notify();
                response
            }
            Err(error) => {
                self.set_failure(error);
                cx.notify();
                crate::EventResponse::new().stop()
            }
        }
    }

    fn begin_script_transaction(&self) -> Result<ScriptViewTransaction, String> {
        let runtime = self
            .lifecycle
            .runtime()
            .try_borrow_mut()
            .map_err(|_| "UI runtime state is already borrowed".to_owned())?
            .begin_transaction()
            .map_err(|error| error.to_string())?;
        Ok(ScriptViewTransaction {
            runtime,
            engine: self.engine.execution_checkpoint(),
            lifecycle: self.lifecycle.execution_checkpoint(),
        })
    }

    fn rollback_script_transaction(
        &mut self,
        transaction: ScriptViewTransaction,
    ) -> Result<(), String> {
        let runtime = self.lifecycle.runtime();
        let runtime_result = match runtime.try_borrow_mut() {
            Ok(mut runtime) => runtime
                .restore(transaction.runtime)
                .map_err(|error| error.to_string()),
            Err(_) => Err("UI runtime state is already borrowed".to_owned()),
        };
        self.engine.restore_execution_checkpoint(transaction.engine);
        self.lifecycle
            .restore_execution_checkpoint(transaction.lifecycle);
        runtime_result
    }

    fn run_script_transaction<T>(
        &mut self,
        operation: impl FnOnce(&mut Self) -> Result<T, ScriptFailure>,
    ) -> Result<T, ScriptFailure> {
        let interaction_contracts = self.active_interaction_contracts()?;
        let transaction = self
            .begin_script_transaction()
            .map_err(ScriptFailure::from)?;
        match operation(self) {
            Ok(value) => {
                let runtime = self.lifecycle.runtime();
                let commit = match runtime.try_borrow_mut() {
                    Ok(mut runtime) => runtime
                        .commit_transaction()
                        .map_err(|error| error.to_string()),
                    Err(_) => Err("UI runtime state is already borrowed".to_owned()),
                };
                match commit {
                    Ok(()) => {
                        // Only a successful commit can invalidate an active
                        // owner. Keep earlier successful batch invalidations
                        // even if a later delivery rolls back.
                        self.invalidate_changed_interaction_contracts(interaction_contracts);
                        Ok(value)
                    }
                    Err(error) => {
                        let rollback = self.rollback_script_transaction(transaction);
                        Err(ScriptFailure::plain(rollback.map_or_else(
                            |rollback| {
                                format!(
                                    "transaction commit failed: {error}; rollback also failed: {rollback}"
                                )
                            },
                            |()| format!("transaction commit failed: {error}"),
                        )))
                    }
                }
            }
            Err(error) => {
                let rollback = self.rollback_script_transaction(transaction);
                match rollback {
                    Ok(()) => Err(error),
                    Err(rollback) => Err(error
                        .append_context(format!("transaction rollback also failed: {rollback}"))),
                }
            }
        }
    }

    fn collect_timings(&mut self) {
        self.timings.extend(self.engine.take_timings());
        if self.timings.len() > 200 {
            self.timings.drain(0..self.timings.len() - 200);
        }
    }

    #[allow(clippy::too_many_lines)]
    fn poll_async(&mut self, cx: &mut Context<Self>) {
        if self.state.get() == ScriptViewState::Suspended {
            if let Err(error) = self.collect_suspended_deliveries() {
                self.set_plain_failure(error.to_string());
                cx.notify();
            }
            return;
        }
        if self.state.get() == ScriptViewState::Disposed {
            return;
        }
        let window = self.host.native_window();
        for extension in self.factory.extensions.iter() {
            extension.poll(window, cx);
        }
        self.report_presentation_diagnostics(cx);
        self.process_window_commands(cx);
        self.sync_program();
        let generation = self.lifecycle.generation();
        let runtime = self.lifecycle.runtime();
        let root = self.lifecycle.root_path().clone();
        let (deliveries, dirty, pending_dispatch, virtual_requests, repaint) = {
            let mut runtime = runtime.borrow_mut();
            runtime.flush_geometry_dependencies();
            let _ = runtime.assets.retain_decode_generation(generation);
            let now = runtime.clock.now();
            let mut deliveries = runtime.tasks.drain(generation);
            deliveries.extend(runtime.subscriptions.drain(generation));
            deliveries.extend(runtime.timers.drain(now, generation));
            runtime.trace_subscription_closures();
            if let Ok(asset_deliveries) = runtime.assets.drain_image_decodes(generation) {
                deliveries.extend(asset_deliveries);
            }
            runtime.queue_async(deliveries);
            let deliveries = runtime.take_window_async(&self.window_id, &root);
            (
                deliveries,
                runtime.has_window_dirty(&root),
                runtime.has_window_pending_dispatch(&root),
                runtime.has_virtual_requests(),
                runtime.take_window_repaint(&self.window_id),
            )
        };
        let has_script_work =
            !deliveries.is_empty() || dirty || pending_dispatch || virtual_requests;
        if self.motion_waits_for_clock
            && self.last_motion_sample != Some(runtime.borrow().clock.now())
        {
            self.motion_waits_for_clock = false;
            cx.notify();
        }
        if !has_script_work && !repaint {
            return;
        }

        let (delivery_changed, delivery_error) = self.deliver_async_batch(deliveries);
        let result = if dirty || pending_dispatch || virtual_requests {
            let started = Instant::now();
            let result = self.run_script_transaction(|view| {
                let mut changed = view.invoke_pending_effects()?;
                let result = view.lifecycle.realize_virtual_requests(&mut view.engine);
                changed |= result.map_err(|error| view.lifecycle_failure(&error, None))?;
                let result = view.lifecycle.render_dirty(&mut view.engine);
                changed |= result.map_err(|error| view.lifecycle_failure(&error, None))?;
                Ok(changed || delivery_changed)
            });
            self.render_statistics.polls += 1;
            self.render_statistics.poll_time += started.elapsed();
            result
        } else {
            Ok(delivery_changed)
        };
        let result = match (result, delivery_error) {
            (Ok(_), Some(error)) => Err(error),
            (result, _) => result,
        };
        let notify = match result {
            Ok(changed) => {
                self.process_window_commands(cx);
                changed || repaint
            }
            Err(error) => {
                self.set_failure(error);
                true
            }
        };
        self.collect_timings();
        if notify {
            cx.notify();
        }
    }

    fn deliver_async_batch(
        &mut self,
        deliveries: Vec<crate::AsyncDelivery>,
    ) -> (bool, Option<ScriptFailure>) {
        let mut changed = false;
        let mut first_error = None;
        for delivery in deliveries {
            let scope = format!("{:?}", delivery.scope);
            let component = delivery
                .callback
                .component()
                .cloned()
                .or_else(|| delivery.scope.component().cloned());
            let result = self.run_script_transaction(|view| {
                let mut delivery_changed = view.invoke_pending_effects()?;
                let result = view.lifecycle.invoke_async_delivery(&view.engine, delivery);
                let _ =
                    result.map_err(|error| view.lifecycle_failure(&error, component.as_ref()))?;
                delivery_changed |= view.invoke_pending_effects()?;
                let result = view.lifecycle.render_dirty(&mut view.engine);
                let rendered = result.map_err(|error| view.lifecycle_failure(&error, None))?;
                delivery_changed |= rendered;
                Ok(delivery_changed)
            });
            match result {
                Ok(delivery_changed) => {
                    changed |= delivery_changed;
                }
                Err(error) => {
                    self.lifecycle.runtime().borrow_mut().traces.push(
                        crate::RuntimeTraceKind::Task,
                        scope,
                        format!("delivery failed: {}", error.message),
                        None,
                        false,
                    );
                    first_error.get_or_insert(error);
                }
            }
        }
        (changed, first_error)
    }

    fn sync_program(&mut self) {
        let program = self.factory.program();
        if program.compiled.generation() == self.lifecycle.generation() {
            return;
        }
        let interaction_contracts = match self.active_interaction_contracts() {
            Ok(contracts) => contracts,
            Err(error) => {
                self.set_failure(error);
                return;
            }
        };
        let previous_exports = match self.engine.component_exports() {
            Ok(exports) => exports,
            Err(error) => {
                self.set_plain_failure(error.to_string());
                return;
            }
        };
        let previous_renderers = match self.engine.component_renderer_snapshot() {
            Ok(renderers) => renderers,
            Err(error) => {
                self.set_plain_failure(error.to_string());
                return;
            }
        };
        if let Err(error) = self
            .engine
            .restore_component_exports(program.component_exports.clone())
        {
            self.set_plain_failure(error.to_string());
            return;
        }
        if let Err(error) = self
            .engine
            .restore_component_renderers(program.component_renderers.clone())
        {
            self.set_plain_failure(error.to_string());
            let _ = self.engine.restore_component_exports(previous_exports);
            return;
        }
        if let Err(error) =
            self.lifecycle
                .reload(&mut self.engine, program.compiled, &program.state_schema)
        {
            let mut failure = self.lifecycle_failure(&error, None);
            let rollback_exports = self.engine.restore_component_exports(previous_exports);
            let rollback_renderers = self.engine.restore_component_renderers(previous_renderers);
            if let Some(rollback) = rollback_exports.err().or_else(|| rollback_renderers.err()) {
                failure = failure.append_context(format!("rollback failed: {rollback}"));
            }
            self.set_failure(failure);
        } else {
            self.invalidate_changed_interaction_contracts(interaction_contracts);
        }
    }

    #[cfg(feature = "dev-reload")]
    fn poll_reload(&mut self, cx: &mut Context<Self>) {
        let Some(watcher) = &self.watcher else {
            return;
        };
        let batch = match watcher.poll() {
            Ok(batch) => batch,
            Err(error) => {
                self.set_plain_failure(error.to_string());
                cx.notify();
                return;
            }
        };
        if batch.paths.is_empty() {
            return;
        }
        // A rejected batch is tried again with the next edit, so fixing one file
        // also applies the other files of the batch that failed.
        let mut paths = batch.paths;
        paths.append(&mut self.failed_reload_paths);
        if self.state.get() == ScriptViewState::Suspended {
            self.pending_reload_paths.extend(paths);
            return;
        }
        let result = self.reload_changed_paths(&paths);
        match result {
            Ok(()) => self.clear_failure(),
            Err(error) => {
                self.failed_reload_paths = paths;
                self.set_failure(error);
            }
        }
        self.collect_timings();
        cx.notify();
    }

    #[cfg(feature = "dev-reload")]
    fn apply_pending_reload_on_resume(&mut self) -> Option<ScriptFailure> {
        let paths = std::mem::take(&mut self.pending_reload_paths);
        if paths.is_empty() {
            return None;
        }
        // A broken edit does not strand the retained view. Resume keeps using
        // the last successfully compiled program and exposes the candidate
        // error through the normal development error banner.
        self.reload_changed_paths(&paths).err()
    }

    #[cfg(feature = "dev-reload")]
    fn reload_changed_paths(&mut self, paths: &BTreeSet<PathBuf>) -> Result<(), ScriptFailure> {
        let theme_path = self.theme_path.canonicalize().ok();
        let style_path = self.style_path.canonicalize().ok();
        let themes_root = self.ui_root.join("themes").canonicalize().ok();
        let tokens_path = self.ui_root.join(TOKEN_BASE_FILE).canonicalize().ok();
        let theme_changed = tokens_path
            .as_ref()
            .is_some_and(|tokens| paths.contains(tokens))
            || theme_path
                .as_ref()
                .is_some_and(|theme| paths.contains(theme))
            || themes_root
                .as_ref()
                .is_some_and(|themes_root| paths.iter().any(|path| path.starts_with(themes_root)));
        let style_changed = style_path
            .as_ref()
            .is_some_and(|styles| paths.contains(styles))
            || paths.iter().any(|path| path.ends_with(&self.style_path));
        let locale_root = self.ui_root.join("locales").canonicalize().ok();
        let locale_changed = locale_root
            .as_ref()
            .is_some_and(|locale_root| paths.iter().any(|path| path.starts_with(locale_root)));
        let assets_root = self.ui_root.join("assets").canonicalize().ok();
        let assets_changed = assets_root
            .as_ref()
            .is_some_and(|assets_root| paths.iter().any(|path| path.starts_with(assets_root)));
        let manifest_path = self.ui_root.join("app.toml").canonicalize().ok();
        let manifest_changed = manifest_path
            .as_ref()
            .is_some_and(|manifest| paths.contains(manifest));
        let script_changed = paths.iter().any(|path| {
            path.extension().and_then(|extension| extension.to_str()) == Some("rhai")
                && Some(path) != theme_path.as_ref()
                && Some(path) != tokens_path.as_ref()
                && Some(path) != style_path.as_ref()
                && !path.ends_with(&self.style_path)
                && !locale_root
                    .as_ref()
                    .is_some_and(|locale_root| path.starts_with(locale_root))
                && !themes_root
                    .as_ref()
                    .is_some_and(|themes_root| path.starts_with(themes_root))
        });

        // A theme edit is a candidate until it passes the components' token
        // requirements, together with any scripts edited in the same batch.
        let theme = if theme_changed {
            Some(self.theme_candidate().map_err(ScriptFailure::from)?)
        } else {
            None
        };
        if script_changed {
            self.reload_scripts(paths, theme.as_ref().map(|candidate| &candidate.themes))
        } else {
            Ok(())
        }
        .and_then(|()| {
            let Some(candidate) = theme else {
                return Ok(());
            };
            validate_component_tokens(&candidate.themes, &self.factory.program().component_exports)
                .map_err(|error| ScriptFailure::plain(error.to_string()))?;
            self.commit_theme(candidate);
            Ok(())
        })
        .and_then(|()| {
            if style_changed {
                self.reload_component_styles()
            } else {
                Ok(())
            }
        })
        .and_then(|()| {
            if locale_changed {
                self.reload_locales().map_err(ScriptFailure::from)
            } else {
                Ok(())
            }
        })
        .and_then(|()| {
            if assets_changed {
                self.reload_assets().map_err(ScriptFailure::from)
            } else {
                Ok(())
            }
        })
        .and_then(|()| {
            if manifest_changed {
                self.reload_manifest().map_err(ScriptFailure::from)
            } else {
                Ok(())
            }
        })
    }

    #[cfg(feature = "dev-reload")]
    fn reload_scripts(
        &mut self,
        changed_paths: &BTreeSet<PathBuf>,
        candidate_themes: Option<&ThemeManager>,
    ) -> Result<(), ScriptFailure> {
        let source = fs::read_to_string(&self.entry)
            .map_err(|error| ScriptFailure::plain(error.to_string()))?;
        let modules = discover_modules(
            &self.ui_root,
            &self.entry,
            &self.theme_path,
            &self.style_path,
        )
        .map_err(|error| ScriptFailure::plain(error.to_string()))?;
        let file_source = FileScriptSource::new(&self.ui_root, modules)
            .map_err(|error| ScriptFailure::plain(error.to_string()))?;
        let root = self
            .ui_root
            .canonicalize()
            .map_err(|error| ScriptFailure::plain(error.to_string()))?;
        let changed_modules = changed_module_ids(&root, changed_paths);
        let mut candidate_engine = self.engine.candidate_engine();
        configure_extension_engine(&self.factory.extensions, &mut candidate_engine)
            .map_err(ScriptFailure::plain)?;
        let mut candidate_cache = self.module_cache.clone();
        let refresh = candidate_cache
            .refresh(candidate_engine.engine(), &file_source, changed_modules)
            .map_err(|error| ScriptFailure::plain(error.to_string()))?;
        let resolver =
            RestrictedModuleResolver::from_source_with_cache(&file_source, &candidate_cache)
                .map_err(|error| ScriptFailure::plain(error.to_string()))?;
        let candidate = candidate_engine.with_program_preparation(|engine| {
            engine.set_module_resolver(resolver);
            preload_component_modules(engine, file_source.module_ids())
                .map_err(|error| ScriptFailure::plain(error.to_string()))?;
            let candidate = engine
                .compile_self_contained_named(&self.entry.to_string_lossy(), &source)
                .map_err(|error| self.runtime_failure_with_engine(engine, &error, None))?;
            let state_schema = engine
                .root_state_schema(&candidate)
                .map_err(|error| self.runtime_failure_with_engine(engine, &error, None))?;
            let program_exports = engine
                .component_exports()
                .map_err(|error| ScriptFailure::plain(error.to_string()))?;
            let program_renderers = engine
                .component_renderer_snapshot()
                .map_err(|error| ScriptFailure::plain(error.to_string()))?;
            Ok::<_, ScriptFailure>((candidate, state_schema, program_exports, program_renderers))
        });
        let result = candidate.and_then(
            |(candidate, state_schema, program_exports, program_renderers)| {
                let program_compiled = candidate.clone();
                let program_schema = state_schema.clone();
                load_file_component_styles(
                    candidate_engine.engine(),
                    &self.style_path,
                    &program_exports,
                )
                .map_err(|error| ScriptFailure::plain(error.to_string()))?;
                // Components may declare tokens the themes must provide, as at
                // preparation.
                {
                    let runtime = self.lifecycle.runtime();
                    let runtime = runtime.borrow();
                    if let Some(themes) = candidate_themes.or(runtime.theme.as_ref()) {
                        validate_component_tokens(themes, &program_exports)
                            .map_err(|error| ScriptFailure::plain(error.to_string()))?;
                    }
                }
                if self.state.get() != ScriptViewState::Suspended {
                    if let Err(error) =
                        self.lifecycle
                            .reload(&mut candidate_engine, candidate, &state_schema)
                    {
                        return Err(self.lifecycle_failure_with_engine(
                            &candidate_engine,
                            &error,
                            None,
                        ));
                    }
                    self.engine = candidate_engine;
                }
                self.module_cache = candidate_cache;
                self.factory.update_program(
                    program_compiled,
                    program_schema,
                    program_exports,
                    program_renderers,
                );
                Ok(())
            },
        );
        if result.is_ok() {
            self.trace_script_reload(refresh.affected.len(), refresh.compiled.len());
        }
        result
    }

    #[cfg(feature = "dev-reload")]
    fn trace_script_reload(&self, affected: usize, compiled: usize) {
        self.lifecycle.runtime().borrow_mut().traces.push(
            crate::RuntimeTraceKind::Reload,
            self.lifecycle.root_path().to_string(),
            format!("refreshed {affected} affected module(s), compiled {compiled}"),
            None,
            false,
        );
    }

    /// Build the reloaded token base and themes without making them visible:
    /// the caller checks them against the components and then commits.
    #[cfg(feature = "dev-reload")]
    fn theme_candidate(&self) -> Result<ThemeCandidate, String> {
        let tokens_path = self.ui_root.join(TOKEN_BASE_FILE);
        let mut layers = self.factory.theme_layers.borrow().clone();
        let base = if tokens_path.exists() {
            let source = fs::read_to_string(&tokens_path).map_err(|error| error.to_string())?;
            let base = crate::load_token_base(
                self.engine.engine(),
                &tokens_path.to_string_lossy(),
                &source,
            )
            .map_err(|error| error.to_string())?;
            layers.base = Some(base.clone());
            Some(base)
        } else {
            None
        };
        let source = fs::read_to_string(&self.theme_path).map_err(|error| error.to_string())?;
        let primary = crate::load_theme_with_layers(
            self.engine.engine(),
            layers.base.as_ref(),
            &self.theme_path.to_string_lossy(),
            &source,
            &layers.overrides,
        )
        .map_err(|error| error.to_string())?;
        let previous = self
            .lifecycle
            .runtime()
            .borrow()
            .theme
            .as_ref()
            .map(|themes| themes.app_preference().clone());
        let mut themes = load_theme_directory(
            self.engine.engine(),
            &self.ui_root.join("themes"),
            &primary,
            &layers,
        )
        .map_err(|error| error.to_string())?;
        if let Some(previous) = previous {
            themes
                .set_app(previous)
                .map_err(|error| error.to_string())?;
        }
        let theme = themes
            .resolve(
                Some(&self.window_id),
                Some(&ComponentInstancePath::root("App", &self.window_id)),
                SystemAppearance::Dark,
            )
            .map_err(|error| error.to_string())?
            .variant()
            .clone();
        Ok(ThemeCandidate {
            base,
            themes,
            theme,
        })
    }

    #[cfg(feature = "dev-reload")]
    fn commit_theme(&mut self, candidate: ThemeCandidate) {
        if let Some(base) = candidate.base {
            self.factory.theme_layers.borrow_mut().base = Some(base);
        }
        self.theme = candidate.theme;
        let runtime = self.lifecycle.runtime();
        runtime.borrow_mut().theme = Some(candidate.themes);
        runtime.borrow_mut().mark_all_windows_dirty();
    }

    #[cfg(feature = "dev-reload")]
    fn reload_component_styles(&mut self) -> Result<(), ScriptFailure> {
        let components = self
            .engine
            .component_exports()
            .map_err(|error| ScriptFailure::plain(error.to_string()))?;
        let styles = self
            .load_current_component_styles(&components)
            .map_err(ScriptFailure::from)?;
        self.run_script_transaction(|view| {
            let changed = view
                .lifecycle
                .runtime()
                .borrow_mut()
                .replace_component_styles_from_host(styles);
            if changed && view.state.get() == ScriptViewState::Active {
                let result = view.lifecycle.render_dirty(&mut view.engine);
                result.map_err(|error| view.lifecycle_failure(&error, None))?;
            }
            Ok(())
        })
    }

    #[cfg(feature = "dev-reload")]
    fn load_current_component_styles(
        &self,
        components: &ComponentRegistry,
    ) -> Result<ComponentStyleSheet, String> {
        load_file_component_styles(self.engine.engine(), &self.style_path, components)
            .map_err(|error| error.to_string())
    }

    #[cfg(feature = "dev-reload")]
    fn reload_locales(&mut self) -> Result<(), String> {
        let runtime = self.lifecycle.runtime();
        let previous = runtime
            .borrow()
            .locale
            .as_ref()
            .map(|locale| locale.app_locale().to_owned());
        let mut locales =
            load_locale_directory(self.engine.engine(), &self.ui_root.join("locales"))
                .map_err(|error| error.to_string())?;
        if let (Some(previous), Some(locales)) = (&previous, &mut locales) {
            let _ = locales.set_app(previous);
        }
        let mut runtime = runtime.borrow_mut();
        runtime.locale = locales;
        runtime.mark_all_windows_dirty();
        Ok(())
    }

    #[cfg(feature = "dev-reload")]
    fn reload_assets(&mut self) -> Result<(), String> {
        let runtime = self.lifecycle.runtime();
        let mut runtime = runtime.borrow_mut();
        runtime
            .assets
            .refresh_namespace("app")
            .map_err(|error| error.to_string())?;
        runtime.mark_all_windows_dirty();
        Ok(())
    }

    #[cfg(feature = "dev-reload")]
    fn reload_manifest(&mut self) -> Result<(), String> {
        let manifest =
            load_file_manifest(&self.ui_root, &self.entry).map_err(|error| error.to_string())?;
        let runtime = self.lifecycle.runtime();
        let mut runtime = runtime.borrow_mut();
        manifest
            .activate(&mut runtime.capabilities)
            .map_err(|error| error.to_string())?;
        runtime.mark_all_windows_dirty();
        Ok(())
    }
}

fn sample_motion_domain(
    runtime: &mut UiRuntimeState,
    domain: &str,
    now: Instant,
) -> (crate::MotionFrame, Vec<crate::MotionTimelineEvent>) {
    let frame = runtime.motions.tick_scope(now, domain);
    runtime.motion_values = runtime.motions.snapshot(now);
    let ghosts = std::mem::take(&mut runtime.motion_ghosts);
    let mut retained = Vec::with_capacity(ghosts.len());
    for ghost in ghosts {
        if ghost.domain != domain || runtime.motions.is_node_scope_active(&ghost.path) {
            retained.push(ghost);
        } else {
            runtime.motions.cancel_node_scope(&ghost.path);
        }
    }
    runtime.motion_ghosts = retained;
    let events = runtime.motions.drain_timeline_events_for_domain(domain);
    (frame, events)
}

#[cfg(feature = "dev-reload")]
fn changed_module_ids(root: &Path, changed_paths: &BTreeSet<PathBuf>) -> Vec<ModuleId> {
    changed_paths
        .iter()
        .filter_map(|path| {
            let relative = path.strip_prefix(root).ok()?;
            (relative.extension().and_then(|value| value.to_str()) == Some("rhai"))
                .then(|| {
                    ModuleId::parse(
                        relative
                            .with_extension("")
                            .components()
                            .map(|component| component.as_os_str().to_string_lossy())
                            .collect::<Vec<_>>()
                            .join("/"),
                    )
                    .ok()
                })
                .flatten()
        })
        .collect()
}

impl Drop for ScriptHostView {
    fn drop(&mut self) {
        self.release_view();
    }
}

#[derive(Debug, Error)]
pub enum ScriptViewError {
    #[error("failed to read script entry `{path}`: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error(transparent)]
    Runtime(#[from] RuntimeError),
    #[error(transparent)]
    Lifecycle(#[from] crate::LifecycleError),
    #[error("{message}")]
    ScriptDiagnostic {
        message: String,
        diagnostic: Box<Diagnostic>,
    },
    #[error("failed to open GPUI window: {0}")]
    Window(String),
    #[error("script view ID `{0}` must be 1-64 ASCII alphanumeric, `_`, or `-` characters")]
    InvalidId(String),
    #[error("script view `{0}` is already mounted in this host")]
    DuplicateView(String),
    #[error("Host `{0}` is already bound to a different native window")]
    WrongNativeWindow(String),
    #[error("window `{window}` already has script command owner `{owner}`")]
    WindowCommandOwner { window: String, owner: String },
    #[error("script view `{0}` has been disposed")]
    DisposedView(String),
    #[error("script view `{0}` is suspended; resume it before rendering or interaction")]
    SuspendedView(String),
    #[error("script view suspend failed: {0}")]
    Suspend(String),
    #[error("script view resume failed: {0}")]
    Resume(String),
    #[error(
        "key binding `{keystrokes}` ({context:?}) conflicts: `{existing:?}` is already bound, requested `{requested:?}`"
    )]
    KeyBindingConflict {
        keystrokes: String,
        context: Option<String>,
        existing: ActionId,
        requested: ActionId,
    },
    #[error("failed to load UI theme: {0}")]
    Theme(String),
    #[error(transparent)]
    ComponentStyle(#[from] ComponentStyleError),
    #[error("failed to load UI locale: {0}")]
    Locale(String),
    #[error("runtime extension failed: {0}")]
    Extension(String),
    #[error("failed to decode application manifest: {0}")]
    Manifest(String),
    #[error("`{0}` supplies an in-memory source; it applies only to `ScriptView::sources`")]
    SourceOption(&'static str),
    #[error("application manifest entry `{manifest}` does not match host entry `{host}`")]
    ManifestEntry { manifest: ModuleId, host: ModuleId },
    #[error(transparent)]
    Capability(#[from] CapabilityError),
    #[error(transparent)]
    Async(#[from] crate::AsyncRuntimeError),
    #[error(transparent)]
    Responsive(#[from] ResponsiveError),
    #[error(transparent)]
    Dependency(#[from] DependencyError),
    #[error(transparent)]
    ComponentExport(#[from] ComponentExportError),
    #[error(transparent)]
    Action(#[from] ActionError),
    #[error(transparent)]
    Signal(#[from] crate::SignalError),
    #[error(transparent)]
    NativeCollection(#[from] crate::NativeCollectionError),
    #[error(transparent)]
    Document(#[from] crate::DocumentError),
    #[error(transparent)]
    ElementRef(#[from] crate::ElementRefError),
    #[error(transparent)]
    Overlay(#[from] crate::OverlayError),
    #[error("Rhai module path `{0}` is outside the UI root")]
    ModulePath(PathBuf),
    #[error(transparent)]
    ModuleId(#[from] crate::ModuleIdError),
    #[error(transparent)]
    ScriptSource(#[from] crate::ScriptSourceError),
    #[error(transparent)]
    Asset(#[from] crate::AssetError),
    #[error(transparent)]
    Font(#[from] crate::FontError),
    #[error(transparent)]
    Accessibility(#[from] crate::AccessibilityError),
    #[error(transparent)]
    Automation(#[from] crate::AutomationError),
    #[cfg(feature = "dev-reload")]
    #[error(transparent)]
    Watcher(#[from] crate::WatcherError),
}

impl ScriptViewError {
    #[must_use]
    pub fn diagnostic(&self) -> Option<&Diagnostic> {
        match self {
            Self::ScriptDiagnostic { diagnostic, .. } => Some(diagnostic),
            _ => None,
        }
    }
}

impl From<ScriptViewError> for ScriptFailure {
    fn from(error: ScriptViewError) -> Self {
        match error {
            ScriptViewError::ScriptDiagnostic {
                message,
                diagnostic,
            } => Self::with_diagnostic(message, *diagnostic),
            error => Self::plain(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WindowCommand;

    #[test]
    fn motion_frame_freezes_only_events_present_at_its_sample_boundary() {
        let now = Instant::now();
        let domain = "window:w/view:v/root";
        let source = |name: &str| {
            crate::MotionTimeline::new(
                name,
                crate::MotionTimelineStep::Track(crate::MotionTrack {
                    target: ".".to_owned(),
                    source: crate::MotionSource::Transition(crate::MotionTransition::new(
                        crate::MotionProperty::Opacity,
                        0.0,
                        1.0,
                        1,
                    )),
                }),
            )
        };
        let mut runtime = UiRuntimeState::new();
        runtime
            .motions
            .start_timeline(
                ComponentInstancePath::root("UiNode", format!("{domain}/first")),
                source("first"),
                now,
            )
            .unwrap();
        let (_, committed) = sample_motion_domain(
            &mut runtime,
            domain,
            now + std::time::Duration::from_millis(1),
        );
        assert_eq!(committed.len(), 1);

        let later = runtime
            .motions
            .start_timeline(
                ComponentInstancePath::root("UiNode", format!("{domain}/later")),
                source("later"),
                now,
            )
            .unwrap();
        runtime.motions.cancel_timeline(&later).unwrap();
        assert_eq!(committed.len(), 1, "the committed batch is immutable");
        assert_eq!(
            runtime
                .motions
                .drain_timeline_events_for_domain(domain)
                .len(),
            1,
            "events created after sampling remain for the next rendered frame"
        );
    }

    fn write_manifest(directory: &Path) {
        fs::write(
            directory.join("app.toml"),
            "entry = \"main\"\nruntime_api = 3\n",
        )
        .unwrap();
    }

    fn start_prepared(
        mut prepared: PreparedScriptView,
        view_id: &str,
        window_id: &str,
    ) -> (RuntimeEngine, ScriptLifecycle) {
        let program = prepared.factory.program();
        let lifecycle = prepared
            .factory
            .mount_lifecycle(
                &mut prepared.engine,
                program,
                view_id,
                window_id,
                WindowCommandPolicy::Disabled,
                true,
                None,
            )
            .unwrap();
        (prepared.engine, lifecycle)
    }

    #[test]
    fn error_banner_policy_defaults_on_and_can_be_disabled() {
        assert!(ScriptViewConfig::new("default").show_error_banner);
        assert!(
            !ScriptViewConfig::new("custom")
                .show_error_banner(false)
                .show_error_banner
        );
    }

    #[test]
    fn structured_script_error_keeps_human_display_separate_from_diagnostic() {
        let mut engine = RuntimeEngine::new();
        let compiled = engine
            .compile_named("ui/failure.rhai", "fn view() { throw \"boom\"; }")
            .unwrap();
        let runtime_error = engine.render(&compiled).unwrap_err();
        let diagnostic = Diagnostic::from_runtime(
            &runtime_error,
            &crate::DiagnosticContext {
                source: Some("ui/failure.rhai".to_owned()),
                component: Some(ComponentInstancePath::root("View", "failure")),
                execution_timing: engine.last_failed_timing(),
                ..crate::DiagnosticContext::default()
            },
        );
        let error = ScriptViewError::ScriptDiagnostic {
            message: "human message".to_owned(),
            diagnostic: Box::new(diagnostic.clone()),
        };

        assert_eq!(error.to_string(), "human message");
        assert_eq!(error.diagnostic(), Some(&diagnostic));
        let failure = ScriptFailure::from(error);
        assert_eq!(failure.message, "human message");
        assert_eq!(failure.diagnostic, Some(Box::new(diagnostic)));
    }

    #[test]
    fn initial_mount_failure_returns_a_structured_root_diagnostic() {
        let entry = ModuleId::parse("main").unwrap();
        let mut prepared = ScriptView::sources(
            entry.clone(),
            EmbeddedScriptSource::new(BTreeMap::from([(
                entry,
                "fn view(ctx) { throw \"mount failure\"; }".to_owned(),
            )])),
            include_str!("../../../registry/themes/default_dark.rhai"),
        )
        .prepare()
        .unwrap();
        let program = prepared.factory.program();
        let Err(error) = prepared.factory.mount_lifecycle(
            &mut prepared.engine,
            program,
            "broken-view",
            "main",
            WindowCommandPolicy::Disabled,
            true,
            None,
        ) else {
            panic!("mount unexpectedly succeeded");
        };

        assert!(error.to_string().contains("mount failure"));
        assert!(!error.to_string().contains("component_state"));
        let diagnostic = error.diagnostic().expect("script diagnostic");
        assert_eq!(diagnostic.component.as_deref(), Some("/View[broken-view]"));
        assert_eq!(diagnostic.key.as_deref(), Some("broken-view"));
        assert_eq!(
            diagnostic
                .execution
                .as_ref()
                .map(|execution| &execution.operation),
            Some(&crate::ExecutionOperation::Render)
        );
    }

    #[test]
    fn theme_handle_state_only_advances_for_an_effective_theme_change() {
        let engine = RuntimeEngine::new();
        let dark = crate::load_theme_with_layers(
            engine.engine(),
            Some(
                &crate::load_token_base(
                    engine.engine(),
                    "tokens.rhai",
                    include_str!("../../../registry/tokens.rhai"),
                )
                .unwrap(),
            ),
            "default_dark.rhai",
            include_str!("../../../registry/themes/default_dark.rhai"),
            &crate::ThemeTokenOverrides::default(),
        )
        .unwrap();
        let mut light = dark.clone();
        light.name = "Light".to_owned();
        light.mode = crate::ThemeMode::Light;
        let mut state = ThemeHandleState {
            snapshot: ThemeSnapshot::new(7, dark.clone()),
        };

        assert!(!state.replace(dark));
        assert_eq!(state.snapshot.revision, 7);
        assert!(state.replace(light.clone()));
        assert_eq!(state.snapshot.revision, 8);
        assert_eq!(state.snapshot.variant, light);
        assert!(state.snapshot.variant.tokens.radii.contains_key("md"));
        assert!(
            state
                .snapshot
                .variant
                .tokens
                .typography
                .roles
                .contains_key("body")
        );
    }

    #[test]
    fn reduced_motion_environment_values_are_normalized() {
        assert_eq!(parse_motion_preference("1"), MotionPreference::Reduced);
        assert_eq!(parse_motion_preference("TRUE"), MotionPreference::Reduced);
        assert_eq!(
            parse_motion_preference("reduced"),
            MotionPreference::Reduced
        );
        assert_eq!(parse_motion_preference("0"), MotionPreference::Normal);
    }

    #[test]
    fn retained_descendant_resolves_nearest_scroll_ancestor() {
        let root = crate::UiNode::box_node(vec![
            crate::UiNode::box_node(vec![crate::UiNode::text("target").with_key("target")])
                .with_key("middle"),
        ])
        .with_key("scroll")
        .with_style(&crate::Style::new().overflow_y_scroll());
        let mut tree = crate::RetainedUiTree::new();
        tree.reconcile(root).unwrap();
        let target = tree
            .nodes()
            .find(|node| node.key() == Some("target"))
            .unwrap()
            .id();
        assert_eq!(nearest_scroll_ancestor(&tree, target), tree.root_id());
    }

    #[test]
    fn pointer_callback_return_controls_gpui_propagation() {
        assert_eq!(
            event_response_from_dynamic(&rhai::Dynamic::from("propagate")).propagation(),
            crate::PropagationControl::Continue
        );
        assert_eq!(
            event_response_from_dynamic(&rhai::Dynamic::UNIT).propagation(),
            crate::PropagationControl::Stop
        );
        let response = crate::EventResponse::new()
            .prevent_default()
            .capture_pointer();
        assert_eq!(
            event_response_from_dynamic(&rhai::Dynamic::from(response)),
            response
        );
    }

    #[test]
    fn prepared_view_starts_engine_and_lifecycle_on_mount() {
        let directory = tempfile::tempdir().unwrap();
        let entry = directory.path().join("main.rhai");
        fs::write(&entry, "fn view(ctx) { text(\"prepared\") }").unwrap();
        fs::write(
            directory.path().join("theme.rhai"),
            include_str!("../../../registry/themes/default_dark.rhai"),
        )
        .unwrap();
        write_manifest(directory.path());
        let prepared = ScriptView::files(&entry).prepare().unwrap();
        let (engine, lifecycle) = start_prepared(prepared, "widget", "main");
        assert!(engine.is_current(lifecycle.generation()));
        assert!(lifecycle.root().is_some());
    }

    static EMBEDDED_UI: crate::EmbeddedUi = crate::EmbeddedUi::new(&[
        ("app.toml", b"entry = \"main\"\nruntime_api = 3\n"),
        (
            "theme.rhai",
            include_bytes!("../../../registry/themes/default_dark.rhai"),
        ),
        (
            "main.rhai",
            b"import \"helpers/text\" as words;\nfn view(ctx) { text(words::label()) }",
        ),
        ("helpers/text.rhai", b"fn label() { \"embedded\" }"),
        (
            "themes/nord.rhai",
            include_bytes!("../../../registry/themes/nord.rhai"),
        ),
        (
            "locales/en.rhai",
            include_bytes!("../../../registry/locales/en.rhai"),
        ),
        (
            "assets/icons/check.svg",
            include_bytes!("../../../registry/assets/icons/check.svg"),
        ),
        ("assets/LICENSE.txt", b"ISC"),
        (".DS_Store", b"\0"),
    ]);

    #[test]
    fn an_embedded_tree_prepares_as_its_directory_would() {
        let prepared = ScriptView::embedded(&EMBEDDED_UI).prepare().unwrap();
        {
            let runtime = prepared.factory.runtime.borrow();
            assert_eq!(runtime.theme.as_ref().unwrap().variants().count(), 2);
            assert!(runtime.locale.is_some());
            assert!(
                runtime
                    .assets
                    .load_image(&crate::AssetId::parse("app/icons/check").unwrap())
                    .is_ok()
            );
            assert!(
                runtime
                    .assets
                    .load_image(&crate::AssetId::parse("app/LICENSE").unwrap())
                    .is_err()
            );
        }
        let (_engine, lifecycle) = start_prepared(prepared, "embedded", "main");
        assert!(matches!(
            lifecycle.root().unwrap().kind(),
            crate::UiNodeKind::Text { text } if text == "embedded"
        ));
    }

    #[test]
    fn a_ui_directory_names_its_entry_in_app_toml() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(
            directory.path().join("app.toml"),
            "entry = \"start\"\nruntime_api = 3\n",
        )
        .unwrap();
        fs::write(
            directory.path().join("theme.rhai"),
            include_str!("../../../registry/themes/default_dark.rhai"),
        )
        .unwrap();
        fs::write(
            directory.path().join("start.rhai"),
            "fn view(ctx) { text(\"from start\") }",
        )
        .unwrap();
        let prepared = ScriptView::files(directory.path()).prepare().unwrap();
        let (_engine, lifecycle) = start_prepared(prepared, "directory", "start");
        assert!(matches!(
            lifecycle.root().unwrap().kind(),
            crate::UiNodeKind::Text { text } if text == "from start"
        ));
    }

    #[test]
    fn source_options_and_the_ui_override_follow_the_source() {
        let Err(error) = ScriptView::embedded(&EMBEDDED_UI)
            .theme_sources([("x.rhai".to_owned(), String::new())])
            .prepare()
        else {
            panic!("theme_sources applies to in-memory sources only");
        };
        assert!(matches!(
            error,
            ScriptViewError::SourceOption("theme_sources")
        ));
        // Cargo sets CARGO_MANIFEST_DIR for test binaries: the override reads
        // that directory, which has no app.toml, instead of the embedded tree.
        let Err(ScriptViewError::Io { path, .. }) = ScriptView::embedded(&EMBEDDED_UI)
            .ui_override_env("CARGO_MANIFEST_DIR")
            .prepare()
        else {
            panic!("the override reads files");
        };
        assert_eq!(path, Path::new(env!("CARGO_MANIFEST_DIR")).join("app.toml"));
        assert!(
            ScriptView::embedded(&EMBEDDED_UI)
                .ui_override_env("GPUI_RHAI_TEST_UNSET_VARIABLE")
                .prepare()
                .is_ok()
        );
    }

    #[test]
    fn embedded_host_theme_overrides_cover_primary_and_additional_variants() {
        let entry = ModuleId::parse("main").unwrap();
        let scripts = EmbeddedScriptSource::new(BTreeMap::from([(
            entry.clone(),
            "fn view(ctx) { text(\"theme override\") }".to_owned(),
        )]));
        let overrides = ThemeTokenOverrides {
            colors: BTreeMap::from([(
                "accent".to_owned(),
                crate::Rgba8::from_rgb_hex(0x00aa_55cc),
            )]),
            radii: BTreeMap::from([
                ("pill".to_owned(), crate::Length::Pixels(4.0)),
                ("md".to_owned(), crate::Length::Pixels(7.0)),
                ("lg".to_owned(), crate::Length::Pixels(10.0)),
            ]),
            ..ThemeTokenOverrides::default()
        };
        let prepared = ScriptView::sources(
            entry,
            scripts,
            include_str!("../../../registry/themes/default_dark.rhai"),
        )
        .theme_sources([(
            "nord.rhai".to_owned(),
            include_str!("../../../registry/themes/nord.rhai").to_owned(),
        )])
        .theme_token_overrides(overrides)
        .prepare()
        .unwrap();
        assert_eq!(
            prepared.theme.tokens.radii["md"],
            crate::Variable::Fixed(crate::Length::Pixels(7.0))
        );
        assert_eq!(
            prepared.theme.tokens.color("accent"),
            Some(crate::Rgba8::from_rgb_hex(0x00aa_55cc))
        );

        let mut runtime = prepared.factory.runtime.borrow_mut();
        let themes = runtime.theme.as_mut().unwrap();
        themes
            .set_app(crate::ThemePreference::Fixed {
                selection: ThemeSelection::new("Nord", "Dark"),
            })
            .unwrap();
        assert_eq!(
            themes
                .resolve(None, None, SystemAppearance::Dark)
                .unwrap()
                .variant()
                .tokens
                .radii["md"],
            crate::Variable::Fixed(crate::Length::Pixels(7.0))
        );
    }

    #[test]
    fn prepare_resolves_copied_component_modules() {
        let directory = tempfile::tempdir().unwrap();
        let components = directory.path().join("components");
        fs::create_dir_all(&components).unwrap();
        fs::write(
            components.join("greeting.rhai"),
            "fn Greeting() { text(\"hello\") }",
        )
        .unwrap();
        fs::write(
            directory.path().join("main.rhai"),
            "import \"components/greeting\" as greeting; fn view(ctx) { greeting::Greeting() }",
        )
        .unwrap();
        fs::write(
            directory.path().join("theme.rhai"),
            include_str!("../../../registry/themes/default_dark.rhai"),
        )
        .unwrap();
        write_manifest(directory.path());

        let prepared = ScriptView::files(directory.path().join("main.rhai"))
            .prepare()
            .unwrap();
        let (_, lifecycle) = start_prepared(prepared, "widget", "main");
        let root = lifecycle.root().unwrap();
        assert!(matches!(
            root.kind(),
            crate::UiNodeKind::Text { text } if text == "hello"
        ));
        assert_eq!(
            root.source().map(|source| source.module.as_str()),
            Some("components/greeting")
        );
    }

    #[test]
    fn file_view_applies_the_validated_component_stylesheet() {
        let directory = tempfile::tempdir().unwrap();
        let components = directory.path().join("components");
        fs::create_dir_all(&components).unwrap();
        fs::write(
            components.join("button.rhai"),
            include_str!("../../../registry/components/button.rhai"),
        )
        .unwrap();
        fs::write(
            components.join("spinner.rhai"),
            include_str!("../../../registry/components/spinner.rhai"),
        )
        .unwrap();
        fs::write(
            directory.path().join("main.rhai"),
            r#"import "components/button" as button;
            fn view(ctx) { button::Button(#{ text: "Styled" }) }
            "#,
        )
        .unwrap();
        fs::write(
            directory.path().join("styles.rhai"),
            r#"fn component_styles() {
                #{ "components/button": #{ root: style().height(px(41)) } }
            }
            "#,
        )
        .unwrap();
        fs::write(
            directory.path().join("theme.rhai"),
            include_str!("../../../registry/themes/default_dark.rhai"),
        )
        .unwrap();
        fs::write(
            directory.path().join(TOKEN_BASE_FILE),
            include_str!("../../../registry/tokens.rhai"),
        )
        .unwrap();
        write_manifest(directory.path());

        let prepared = ScriptView::files(directory.path().join("main.rhai"))
            .prepare()
            .unwrap();
        let (_, lifecycle) = start_prepared(prepared, "widget", "main");
        assert_eq!(
            lifecycle.root().unwrap().style().base.height,
            Some(crate::LayoutLength::Definite(crate::Length::Pixels(41.0)))
        );
    }

    #[test]
    fn secondary_window_engine_restores_compiled_component_exports() {
        let entry = ModuleId::parse("main").unwrap();
        let button = ModuleId::parse("components/button").unwrap();
        let scripts = EmbeddedScriptSource::new(BTreeMap::from([
            (
                entry.clone(),
                r#"
                    import "components/button" as button;
                    fn view(ctx) {
                        button::Button(#{ text: `Window ${ctx.window_id()}` })
                    }
                "#
                .to_owned(),
            ),
            (
                button,
                include_str!("../../../registry/components/button.rhai").to_owned(),
            ),
            (
                ModuleId::parse("components/spinner").unwrap(),
                include_str!("../../../registry/components/spinner.rhai").to_owned(),
            ),
        ]));
        let prepared = ScriptView::sources(
            entry,
            scripts,
            include_str!("../../../registry/themes/default_dark.rhai"),
        )
        .token_base(include_str!("../../../registry/tokens.rhai"))
        .prepare()
        .unwrap();

        prepared
            .factory
            .runtime
            .borrow_mut()
            .windows
            .request_open(ScriptWindowSpec {
                id: "settings".to_owned(),
                title: "Settings".to_owned(),
                width: 400.0,
                height: 300.0,
                focus: true,
            })
            .unwrap();
        let (_, lifecycle, _) = prepared
            .factory
            .instantiate("settings-view", "settings", None)
            .unwrap();
        assert!(lifecycle.root().is_some());
    }

    #[test]
    fn startup_rejects_manifest_capabilities_missing_from_host() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(
            directory.path().join("main.rhai"),
            "fn view(ctx) { text(\"never starts\") }",
        )
        .unwrap();
        fs::write(
            directory.path().join("theme.rhai"),
            include_str!("../../../registry/themes/default_dark.rhai"),
        )
        .unwrap();
        fs::write(
            directory.path().join("app.toml"),
            "entry = \"main\"\nruntime_api = 3\n[capabilities]\n\"app.missing\" = \"*\"\n",
        )
        .unwrap();

        assert!(matches!(
            ScriptView::files(directory.path().join("main.rhai")).prepare(),
            Err(ScriptViewError::Capability(CapabilityError::Missing(_)))
        ));
    }

    #[test]
    fn embedded_asset_sources_match_file_provider_namespace() {
        let entry = ModuleId::parse("main").unwrap();
        let scripts = EmbeddedScriptSource::new(BTreeMap::from([(
            entry.clone(),
            r#"
                fn state_schema() {
                    #{ fields: #{ image: #{ schema: #{ type: "handle", kind: "image" },
                        "default": #{ type: "handle", value: #{ kind: "image", id: 0 } } } } }
                }
                fn init(ctx) { ctx.set_state("image", ctx.load_image(asset("app/check"))); }
                fn view(ctx) { image(ctx.get_state("image")) }
            "#
            .to_owned(),
        )]));
        let prepared = ScriptView::sources(
            entry,
            scripts,
            include_str!("../../../registry/themes/default_dark.rhai"),
        )
        .asset_sources([(
            "check".to_owned(),
            AssetData {
                mime_type: "image/svg+xml".to_owned(),
                bytes: include_bytes!("../../../registry/assets/icons/check.svg").to_vec(),
            },
        )])
        .prepare()
        .unwrap();
        let (_, lifecycle) = start_prepared(prepared, "asset-view", "main");
        assert!(matches!(
            lifecycle.root().unwrap().kind(),
            crate::UiNodeKind::Image {
                source: crate::ImageSourceSpec::Handle(handle),
            } if handle.id() != 0
        ));
    }

    #[test]
    fn embedded_font_sources_are_validated_and_retained_for_mount() {
        let entry = ModuleId::parse("main").unwrap();
        let scripts = EmbeddedScriptSource::new(BTreeMap::from([(
            entry.clone(),
            "fn view(ctx) { text(\"font probe\") }".to_owned(),
        )]));
        let font =
            crate::FontSource::new("Art Display", [b"OTTO".as_slice(), &[0, 1, 2, 3]].concat())
                .unwrap();
        let prepared = ScriptView::sources(
            entry,
            scripts,
            include_str!("../../../registry/themes/default_dark.rhai"),
        )
        .font_source(font)
        .prepare()
        .unwrap();
        assert_eq!(prepared.fonts.len(), 1);
        assert_eq!(prepared.fonts[0].label(), "Art Display");
    }

    #[test]
    fn embedded_runtime_clock_is_installed_before_initial_render() {
        let entry = ModuleId::parse("main").unwrap();
        let scripts = EmbeddedScriptSource::new(BTreeMap::from([(
            entry.clone(),
            "fn view(ctx) { text(\"clock probe\") }".to_owned(),
        )]));
        let start = std::time::Instant::now();
        let manual = crate::ManualRuntimeClock::new(start);
        let prepared = ScriptView::sources(
            entry,
            scripts,
            include_str!("../../../registry/themes/default_dark.rhai"),
        )
        .runtime_clock(manual.clock())
        .prepare()
        .unwrap();

        manual.advance(std::time::Duration::from_millis(48));
        assert_eq!(
            prepared.factory.runtime.borrow().clock.now(),
            start + std::time::Duration::from_millis(48)
        );
    }

    #[test]
    fn installed_lucide_icons_preload_from_files_and_embedded_sources() {
        let cached = |prepared: &PreparedScriptView, name: &str| {
            prepared
                .factory
                .runtime
                .borrow()
                .assets
                .cached_image(&AssetId::parse(format!("app/lucide/{name}")).unwrap())
                .is_ok()
        };
        let house = gpui_rhai_registry::lucide_icon("house").unwrap();
        let entry = ModuleId::parse("main").unwrap();
        let prepared = ScriptView::sources(
            entry.clone(),
            EmbeddedScriptSource::new(BTreeMap::from([(
                entry,
                "fn view(ctx) { image_source(asset(\"app/lucide/house\")) }".to_owned(),
            )])),
            include_str!("../../../registry/themes/default_dark.rhai"),
        )
        .asset_sources([(
            "lucide/house".to_owned(),
            AssetData {
                mime_type: "image/svg+xml".to_owned(),
                bytes: house.as_bytes().to_vec(),
            },
        )])
        .prepare()
        .unwrap();
        assert!(cached(&prepared, "house"));

        let directory = tempfile::tempdir().unwrap();
        let ui = directory.path().join("ui");
        fs::create_dir_all(ui.join("assets/lucide")).unwrap();
        fs::write(ui.join("assets/lucide/house.svg"), house).unwrap();
        fs::write(
            ui.join("main.rhai"),
            "fn view(ctx) { image_source(asset(\"app/lucide/house\")) }\n",
        )
        .unwrap();
        fs::write(
            ui.join("theme.rhai"),
            include_str!("../../../registry/themes/default_dark.rhai"),
        )
        .unwrap();
        fs::write(ui.join("app.toml"), "entry = \"main\"\nruntime_api = 3\n").unwrap();
        let prepared = ScriptView::files(ui.join("main.rhai")).prepare().unwrap();
        assert!(cached(&prepared, "house"));
    }

    #[test]
    fn declared_component_assets_preload_and_render_without_lifecycle_io() {
        let entry = ModuleId::parse("main").unwrap();
        let component = ModuleId::parse("components/declarative_icon").unwrap();
        let scripts = EmbeddedScriptSource::new(BTreeMap::from([
            (
                entry.clone(),
                r#"
                    import "components/declarative_icon" as declarative_icon;
                    fn view(ctx) { declarative_icon::DeclarativeIcon(#{} ) }
                "#
                .to_owned(),
            ),
            (
                component,
                r#"/* gpui-rhai
{
  "id": "components/declarative_icon",
  "export": "DeclarativeIcon",
  "version": "0.1.0",
  "runtime_api": { "min_inclusive": 3, "max_exclusive": 4 },
  "dependencies": [],
  "capabilities": {},
  "assets": ["icons/check.svg"]
}
*/
define_component(#{
    metadata: #{ id: "components/declarative_icon", "export": "DeclarativeIcon",
        version: "0.1.0", runtime_api: #{ min_inclusive: 3, max_exclusive: 4 },
        dependencies: [], capabilities: #{}, assets: ["icons/check.svg"] },
    schema: #{ props: #{}, state: #{ fields: #{} }, events: #{}, slots: #{}, parts: ["root"] },
    render: Fn("render_DeclarativeIcon")
});
fn DeclarativeIcon(props) { render_component("components/declarative_icon", props) }
fn render_DeclarativeIcon(ctx, props) { image(asset("app/icons/check")) }
"#
                .to_owned(),
            ),
        ]));
        let prepared = ScriptView::sources(
            entry,
            scripts,
            include_str!("../../../registry/themes/default_dark.rhai"),
        )
        .asset_sources([(
            "icons/check".to_owned(),
            AssetData {
                mime_type: "image/svg+xml".to_owned(),
                bytes: include_bytes!("../../../registry/assets/icons/check.svg").to_vec(),
            },
        )])
        .prepare()
        .unwrap();
        assert!(
            prepared
                .factory
                .runtime
                .borrow()
                .assets
                .cached_image(&AssetId::parse("app/icons/check").unwrap())
                .is_ok()
        );
        let (_, lifecycle) = start_prepared(prepared, "asset-view", "main");
        assert!(matches!(
            lifecycle.root().unwrap().kind(),
            crate::UiNodeKind::Image {
                source: crate::ImageSourceSpec::Asset(asset),
            } if asset.as_str() == "app/icons/check"
        ));
    }

    #[test]
    fn missing_declared_component_asset_fails_preparation() {
        let entry = ModuleId::parse("main").unwrap();
        let component = ModuleId::parse("components/missing_asset").unwrap();
        let scripts = EmbeddedScriptSource::new(BTreeMap::from([
            (
                entry.clone(),
                "import \"components/missing_asset\" as missing; fn view(ctx) { missing::MissingAsset(#{} ) }"
                    .to_owned(),
            ),
            (
                component,
                r#"/* gpui-rhai
{
  "id": "components/missing_asset", "export": "MissingAsset", "version": "0.1.0",
  "runtime_api": { "min_inclusive": 3, "max_exclusive": 4 },
  "dependencies": [], "capabilities": {}, "assets": ["icons/missing.svg"]
}
*/
define_component(#{ metadata: #{ id: "components/missing_asset", "export": "MissingAsset",
    version: "0.1.0", runtime_api: #{ min_inclusive: 3, max_exclusive: 4 },
    dependencies: [], capabilities: #{}, assets: ["icons/missing.svg"] },
    schema: #{ props: #{}, state: #{ fields: #{} }, events: #{}, slots: #{}, parts: ["root"] },
    render: Fn("render_MissingAsset") });
fn MissingAsset(props) { render_component("components/missing_asset", props) }
fn render_MissingAsset(ctx, props) { image(asset("app/icons/missing")) }
"#
                .to_owned(),
            ),
        ]));
        let result = ScriptView::sources(
            entry,
            scripts,
            include_str!("../../../registry/themes/default_dark.rhai"),
        )
        .prepare();
        assert!(matches!(result, Err(ScriptViewError::Asset(_))));
    }

    #[test]
    fn file_and_embedded_apps_produce_equivalent_locale_asset_tree() {
        let script = r#"
            fn state_schema() {
                #{ fields: #{ image: #{ schema: #{ type: "handle", kind: "image" },
                    "default": #{ type: "handle", value: #{ kind: "image", id: 0 } } } } }
            }
            fn init(ctx) { ctx.set_state("image", ctx.load_image(asset("app/check"))); }
            fn view(ctx) { row([text(ctx.t("common.loading")), image(ctx.get_state("image"))]) }
        "#;
        let locale = include_str!("../../../registry/locales/en.rhai");
        let theme = include_str!("../../../registry/themes/default_dark.rhai");
        let svg = include_bytes!("../../../registry/assets/icons/check.svg");
        let directory = tempfile::tempdir().unwrap();
        fs::create_dir_all(directory.path().join("locales")).unwrap();
        fs::create_dir_all(directory.path().join("assets")).unwrap();
        fs::write(directory.path().join("main.rhai"), script).unwrap();
        fs::write(directory.path().join("theme.rhai"), theme).unwrap();
        fs::write(
            directory.path().join("app.toml"),
            "entry = \"main\"\nruntime_api = 3\n",
        )
        .unwrap();
        fs::write(directory.path().join("locales/en.rhai"), locale).unwrap();
        fs::write(directory.path().join("assets/check.svg"), svg).unwrap();
        let file = ScriptView::files(directory.path().join("main.rhai"))
            .prepare()
            .unwrap();

        let entry = ModuleId::parse("main").unwrap();
        let embedded = ScriptView::sources(
            entry.clone(),
            EmbeddedScriptSource::new(BTreeMap::from([(entry, script.to_owned())])),
            theme,
        )
        .locale_sources([("locales/en.rhai".to_owned(), locale.to_owned())])
        .asset_sources([(
            "check".to_owned(),
            AssetData {
                mime_type: "image/svg+xml".to_owned(),
                bytes: svg.to_vec(),
            },
        )])
        .prepare()
        .unwrap();

        let (_, file) = start_prepared(file, "file-view", "main");
        let (_, embedded) = start_prepared(embedded, "embedded-view", "main");

        for root in [file.root().unwrap(), embedded.root().unwrap()] {
            let crate::UiNodeKind::Box { children } = root.kind() else {
                panic!("equivalence app must render a row");
            };
            assert!(
                matches!(&children[0].kind(), crate::UiNodeKind::Text { text } if text == "Loading")
            );
            assert!(matches!(
                &children[1].kind(),
                crate::UiNodeKind::Image {
                    source: crate::ImageSourceSpec::Handle(handle),
                } if handle.id() == 1
            ));
        }
    }

    #[test]
    fn missing_entry_has_path_aware_error() {
        let path = Path::new("definitely-missing-ui/main.rhai");
        let Err(error) = ScriptView::files(path).prepare() else {
            panic!("missing script unexpectedly prepared");
        };
        assert!(
            error
                .to_string()
                .contains("definitely-missing-ui/main.rhai")
        );
    }

    #[test]
    fn script_window_api_queues_open_and_installs_close_confirmation_handler() {
        let mut engine = RuntimeEngine::new();
        let compiled = engine
            .compile(
                r#"
                    fn state_schema() { #{ fields: #{
                        close_pending: #{ schema: #{ type: "bool" },
                            "default": #{ type: "bool", value: false } }
                    } } }
                    fn close_requested(ctx, payload) {
                        ctx.set_state("close_pending", true);
                    }
                    fn init(ctx) {
                        ctx.set_close_handler(Fn("close_requested"));
                        ctx.open_window("settings", "Settings", 640, 480, true);
                    }
                    fn view(ctx) { text(ctx.window_id()) }
                "#,
            )
            .unwrap();
        let state_schema = engine.root_state_schema(&compiled).unwrap();
        let mut runtime = UiRuntimeState::new();
        runtime.windows.register_open("main").unwrap();
        let runtime = Rc::new(RefCell::new(runtime));
        let mut lifecycle = ScriptLifecycle::new(
            compiled,
            Rc::clone(&runtime),
            ComponentInstancePath::root("App", "main"),
            Some("main".to_owned()),
            BTreeMap::new(),
            &state_schema,
        )
        .unwrap();
        lifecycle.start(&mut engine).unwrap();

        let close_handler = runtime.borrow().windows.close_handler("main").unwrap();
        let _ = lifecycle
            .invoke_callback_transactional(&engine, &close_handler, UiValue::Null)
            .unwrap();
        assert_eq!(
            runtime
                .borrow()
                .component_state
                .get(&ComponentInstancePath::root("App", "main"), "close_pending"),
            Some(&UiValue::Bool(true))
        );

        let mut runtime = runtime.borrow_mut();
        assert!(runtime.windows.close_handler("main").is_some());
        assert!(matches!(
            runtime.windows.drain_commands().iter().map(crate::QueuedWindowCommand::command).collect::<Vec<_>>().as_slice(),
            [WindowCommand::Open(spec)] if spec.id == "settings" && spec.focus
        ));
    }

    #[test]
    fn script_registered_semantic_action_dispatches_generation_bound_callback() {
        let mut engine = RuntimeEngine::new();
        let compiled = engine
            .compile(
                r#"
                    fn state_schema() {
                        #{ fields: #{ count: #{ schema: #{ type: "integer" },
                            "default": #{ type: "integer", value: 0 } } } }
                    }
                    fn increment(ctx, payload) {
                        ctx.set_state("count", ctx.get_state("count") + 1);
                    }
                    fn fire(ctx, payload) { ctx.dispatch_action("counter.increment", ()); }
                    fn init(ctx) { ctx.register_action("counter.increment", Fn("increment")); }
                    fn view(ctx) { text(`${ctx.get_state("count")}`).on_click(Fn("fire")) }
                "#,
            )
            .unwrap();
        let schema = engine.root_state_schema(&compiled).unwrap();
        let runtime = Rc::new(RefCell::new(UiRuntimeState::new()));
        let root_path = ComponentInstancePath::root("App", "main");
        let mut lifecycle = ScriptLifecycle::new(
            compiled,
            Rc::clone(&runtime),
            root_path.clone(),
            Some("main".to_owned()),
            BTreeMap::new(),
            &schema,
        )
        .unwrap();
        lifecycle.start(&mut engine).unwrap();
        let fire = lifecycle
            .root()
            .unwrap()
            .handler("click")
            .unwrap()
            .as_script()
            .unwrap()
            .clone();
        let _ = lifecycle
            .invoke_callback(&engine, &fire, UiValue::Null)
            .unwrap();
        let actions = runtime.borrow_mut().drain_batch().actions;
        for action in actions {
            let _ = lifecycle
                .invoke_callback(&engine, &action.callback, action.payload)
                .unwrap();
        }
        lifecycle.render(&mut engine).unwrap();
        assert_eq!(
            runtime.borrow().component_state.get(&root_path, "count"),
            Some(&UiValue::Integer(1))
        );
    }
}
