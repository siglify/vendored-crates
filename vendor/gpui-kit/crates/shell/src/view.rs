// Modified by Siglify, Inc. Copyright (c) 2026 Siglify, Inc. for modifications.
//! The single bridge between a script view and GPUI's render loop.
//!
//! Every script-defined view, panel, or dialog body is carried by a `ScriptView`
//! entity. [`ShellRoot`](crate::root::ShellRoot) mounts the entity through
//! GPUI's cached-view path, so a clean window frame reuses its rendered subtree
//! without calling this `render` at all. When the entity or one of its retained
//! descendants is dirty, `render` remains deliberately *not* necessarily a
//! script call:
//!
//! ```text
//! dirty view render ─▶ snapshot still valid? ──yes──▶ materialize   (no VM)
//!                          │
//!                          no
//!                          ▼
//!                  script render() ──▶ publish snapshot ──▶ materialize
//! ```
//!
//! The script runs only when something invalidated its snapshot: `cx.notify()`
//! from an event or a task, a hot reload, or a palette change. Everything else
//! replays the description the script already produced. Clean frames skip both
//! operations through GPUI's subtree cache. That is what keeps script and
//! materialization cost proportional to application activity rather than frame
//! rate.

use std::rc::Rc;

use gpui::{
    AbsoluteLength, AnyElement, App, Context, Element, ElementId, EntityId, GlobalElementId,
    InspectorElementId, IntoElement, LayoutId, ParentElement as _, Pixels, Render, Styled as _,
    TextStyleRefinement, Window, div,
};

use crate::{
    engine::{ShellRuntime, ViewObject},
    materialize::materialize,
    policy::Policy,
    runtime::{error_banner, error_overlay},
    snapshot::RenderSnapshot,
};

pub struct ScriptView {
    /// Declared before `runtime` because fields drop in declaration order, and
    /// a script value released after its engine aborts the process. A view that
    /// happens to hold the last reference to the runtime would otherwise free
    /// the VM first and then release this handle into it. The snapshots below
    /// are in the same position: retiring their callbacks releases script
    /// values, so they must go first too.
    ///
    /// This ordering is the only thing that retires a view's callbacks while
    /// the VM that owns them is still alive.
    object: ViewObject,
    /// The published description. `None` only before the first render.
    current: Option<RenderSnapshot>,
    /// The snapshot this one replaced, held one generation longer.
    ///
    /// GPUI can dispatch an event against the elements of a frame that has
    /// already been superseded — a click landing between a rebuild and the
    /// repaint that follows it. Keeping the previous snapshot alive keeps its
    /// callbacks resolvable for exactly that window; anything older is stale and
    /// is meant to resolve to nothing.
    previous: Option<RenderSnapshot>,
    /// Set when script-visible state may have changed, cleared by the rebuild.
    dirty: bool,
    /// Set when the script-visible handle has been released. GPUI may retain
    /// the entity for an older frame, but it must never rebuild after release.
    retired: bool,
    /// The tokens and appearance the current snapshot resolved against.
    theme: Option<crate::theme_tokens::ThemeSnapshotKey>,
    /// The failure of the most recent build, if it failed.
    ///
    /// Held rather than re-derived so a script that throws is not re-run on
    /// every frame: a broken render is exactly as frame-coupled as a working one
    /// if the failure re-triggers the build.
    error: Option<String>,
    /// Whose authority this view's script runs under.
    ///
    /// Captured when the view is constructed rather than read when it is used:
    /// a callback firing three seconds later must run under the grant its own
    /// script was loaded with, and no swap made in between can change that.
    policy: Rc<Policy>,
    ownership: ViewOwnership,
    runtime: Rc<ShellRuntime>,
    /// SIGLIFY: the zoom this view is drawn at instead of the app's
    /// (`set_pixel_scale`). Views nested in it take it from the drawing.
    pixel_scale: Option<f32>,
    /// The zoom the current snapshot's lengths were resolved at.
    built_scale: Option<f32>,
}

/// Which cleanup boundary this view owns.
#[derive(Clone, Copy)]
enum ViewOwnership {
    /// The application root owns application-wide retained state and tasks.
    Root,
    /// A nested view owns only work keyed to its exact GPUI entity identity.
    Nested(EntityId),
}

impl ScriptView {
    /// Under the policy in force where the view was constructed.
    #[cfg(test)]
    pub(crate) fn new(runtime: Rc<ShellRuntime>, object: ViewObject) -> Self {
        Self::with_policy(runtime, object, crate::scope::policy())
    }

    pub(crate) fn with_policy(
        runtime: Rc<ShellRuntime>,
        object: ViewObject,
        policy: Rc<Policy>,
    ) -> Self {
        Self::with_ownership(runtime, object, policy, ViewOwnership::Root)
    }

    pub(crate) fn nested(
        runtime: Rc<ShellRuntime>,
        object: ViewObject,
        policy: Rc<Policy>,
        entity_id: EntityId,
    ) -> Self {
        Self::with_ownership(runtime, object, policy, ViewOwnership::Nested(entity_id))
    }

    fn with_ownership(
        runtime: Rc<ShellRuntime>,
        object: ViewObject,
        policy: Rc<Policy>,
        ownership: ViewOwnership,
    ) -> Self {
        Self {
            object,
            current: None,
            previous: None,
            dirty: true,
            retired: false,
            policy,
            theme: None,
            error: None,
            ownership,
            runtime,
            pixel_scale: None,
            built_scale: None,
        }
    }

    /// Draws this view and the views in it at `scale` instead of the app's
    /// pixel scale (`None`: the app's again): script lengths, rem sizes and
    /// the inherited text size. The script runs again, keeping its state.
    pub fn set_pixel_scale(&mut self, scale: Option<f32>, cx: &mut Context<Self>) {
        if self.pixel_scale != scale {
            self.pixel_scale = scale;
            cx.notify();
        }
    }

    /// Marks the script description as possibly out of date.
    ///
    /// This is what Shell `cx.notify()` means: *my* description may have
    /// changed. Scheduling and coalescing the actual repaint stays with GPUI —
    /// three notifies before the next frame rebuild one snapshot, not three.
    pub fn invalidate(&mut self) {
        self.dirty = true;
    }

    /// Invalidates and notifies: the host changed something the script reads.
    ///
    /// **A host that mutates state a script reads must call this, not
    /// `cx.notify()` alone.** The two are different requests now, and the
    /// difference is the point of this type:
    ///
    /// ```text
    /// cx.notify()  ── draw this view again          (no script runs)
    /// refresh()    ── and the description is stale  (the script runs)
    /// ```
    ///
    /// A bare `notify` is still the right call for a repaint that changes
    /// nothing the script can see. Getting it wrong in the other direction is
    /// visible immediately — the interface simply does not update — which is the
    /// same failure mode as a forgotten `cx.notify()` in GPUI itself, and it is
    /// cheap to find for the same reason.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.invalidate();
        cx.notify();
    }

    /// Replaces the script instance behind this view.
    ///
    /// Hot reload keeps the entity — and therefore the window, the focus and
    /// the element identities — and swaps only what the script produced. The
    /// description that the old instance built is now meaningless, so the view
    /// is invalidated with it.
    pub(crate) fn replace_object(&mut self, object: ViewObject) {
        self.object = object;
        self.dirty = true;
    }

    /// The script state behind this view, for host code that needs to read it.
    pub(crate) fn object(&self) -> &ViewObject {
        &self.object
    }

    /// The published description, if one has been built.
    /// Why the most recent build failed, if it did.
    ///
    /// A view with no snapshot is not the same as a view with nothing to draw:
    /// it means the script threw and the failure was recorded here. A test that
    /// finds `snapshot()` empty should report this rather than the absence,
    /// because the absence is the symptom and this is the cause.
    pub fn build_error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn snapshot(&self) -> Option<&RenderSnapshot> {
        self.current.as_ref()
    }

    /// Whether the next GPUI render will enter the VM.
    /// The authority this view's script runs under.
    pub fn policy(&self) -> Rc<Policy> {
        self.policy.clone()
    }

    pub(crate) fn runtime(&self) -> Rc<ShellRuntime> {
        self.runtime.clone()
    }

    pub(crate) fn application_generation(
        &self,
    ) -> Option<Rc<crate::runtime::ApplicationGeneration>> {
        self.object.application_generation()
    }

    pub fn is_dirty(&self) -> bool {
        !self.retired && self.dirty
    }

    /// Makes a retained entity inert before its store handle is removed.
    /// A rendered GPUI frame may still retain the entity after script release.
    pub(crate) fn retire(&mut self) {
        self.retired = true;
        self.dirty = false;
        self.error = None;
        self.previous = None;
        self.current = None;
    }

    /// Runs the script and publishes what it produced.
    ///
    /// The build is transactional. A replacement snapshot is assembled beside
    /// the live one and swapped in only after the script returns successfully;
    /// a script that throws half-way leaves the previous description, and the
    /// callbacks that belong to it, exactly as they were.
    fn rebuild(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Cleared before the script runs, not after: draining the task queue at
        // the end of a build can notify this same view, and that notify has to
        // survive into the next frame rather than be wiped by the build that
        // was already in flight.
        self.dirty = false;

        let runtime = self.runtime.clone();
        let object = self.object.clone();
        let policy = self.policy.clone();
        let entity = cx.entity();

        match runtime.build_snapshot(&object, Some(entity), policy, window, cx) {
            Ok(snapshot) => {
                // Measured here rather than anywhere else because this is the
                // only place two consecutive descriptions of one view exist at
                // the same time. Nothing acts on the answer: it counts how often
                // a rebuild produced the shape it replaced, which is what a
                // template cache would have to be able to fill instead of
                // rebuild (§20.7 of `docs/gpui-shell.md`). A first build has no
                // predecessor and is not a data point either way.
                if let Some(current) = self.current.as_ref() {
                    runtime
                        .metrics()
                        .record_structure(current.structure() == snapshot.structure());
                }

                // Assigning through `previous` is what retires the snapshot
                // before last: dropping it releases its callbacks.
                self.previous = self.current.replace(snapshot);
                self.error = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }
}

impl Drop for ScriptView {
    fn drop(&mut self) {
        match self.ownership {
            ViewOwnership::Root => {
                if let Some(application) = self.object.application_generation() {
                    self.runtime
                        .release_application_generation_without_context(&application);
                }
            }
            ViewOwnership::Nested(entity_id) => {
                // Child-owned retained records are removed by EntityStore in
                // the same operation that removes the child handle. Reaching
                // back into that RefCell here would re-enter its mutable borrow.
                crate::engine::quickjs::cancel_view_tasks(&self.runtime, entity_id);
            }
        }
    }
}

impl Render for ScriptView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.retired {
            return div().into_any_element();
        }
        let theme = crate::theme_tokens::sync(cx);
        if self.theme.as_ref() != Some(&theme) {
            self.theme = Some(theme);
            self.dirty = true;
        }
        let scale = self.pixel_scale.or_else(crate::value::view_scale);
        if self.built_scale != scale {
            self.built_scale = scale;
            self.dirty = true;
        }
        if self.is_dirty() {
            crate::value::with_view_scale(scale, || self.rebuild(window, cx));
        }
        // HERDR: the view a ShellRoot shows leaves its spinners to it; not over an
        // error banner, which must cover them.
        let may_host = matches!(self.ownership, ViewOwnership::Root) && self.error.is_none();
        let (built, again) = crate::value::with_view_scale(scale, || {
            crate::materialize::build_view(cx.entity_id(), may_host, || self.draw(window, cx))
        });
        if again {
            crate::materialize::wake_view_now(window, cx);
        }
        match self.pixel_scale {
            Some(scale) => Scaled { scale, child: built }.into_any_element(),
            None => built,
        }
    }
}

/// SIGLIFY: lays out, prepaints and paints a view's elements at its own zoom:
/// the views nested in it, lengths resolved while drawing, rem sizes and the
/// text size it inherits.
struct Scaled {
    scale: f32,
    child: AnyElement,
}

impl Scaled {
    fn scoped<R>(&mut self, window: &mut Window, f: impl FnOnce(&mut AnyElement, &mut Window) -> R) -> R {
        let ratio = crate::value::view_ratio(self.scale);
        let rem: Pixels = window.rem_size() * ratio;
        // A size in rems follows the rem size; only one in pixels needs scaling.
        let text = match window.text_style().font_size {
            AbsoluteLength::Pixels(size) => Some(TextStyleRefinement { font_size: Some((size * ratio).into()), ..Default::default() }),
            AbsoluteLength::Rems(_) => None,
        };
        let child = &mut self.child;
        crate::value::with_view_scale(Some(self.scale), || {
            window.with_rem_size(Some(rem), |window| window.with_text_style(text, |window| f(child, window)))
        })
    }
}

impl IntoElement for Scaled {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for Scaled {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.scoped(window, |child, window| child.request_layout(window, cx)), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: gpui::Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.scoped(window, |child, window| {
            child.prepaint(window, cx);
        });
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: gpui::Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.scoped(window, |child, window| child.paint(window, cx));
    }
}

impl ScriptView {
    fn draw(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        match (self.error.as_deref(), self.current.as_ref()) {
            (None, Some(snapshot)) => materialize(&self.runtime, snapshot, window, cx),
            // A build that failed left the last good snapshot in place, so the
            // interface is still there to show. Reporting over it beats
            // replacing it: the reader keeps their scroll, their focus and
            // whatever they were reading, and still learns what broke.
            (Some(message), Some(snapshot)) => div()
                .relative()
                .size_full()
                .child(materialize(&self.runtime, snapshot, window, cx))
                .child(error_banner(message, window, cx))
                .into_any_element(),
            // Nothing to keep: this view has never rendered successfully.
            (Some(message), None) => error_overlay(message, window, cx),
            // Unreachable in practice: a build either publishes a snapshot or
            // records an error. An empty element is the honest answer if it ever
            // is reached, rather than a panic in a render.
            (None, None) => div().into_any_element(),
        }
    }
}
