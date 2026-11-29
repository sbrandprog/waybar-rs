//! `idle_inhibitor` — presentation mode via the Wayland idle-inhibit protocol.
//!
//! The inhibitor is created on the bar's own layer-shell surface, like
//! upstream Waybar: sway 1.11+ ignores an inhibitor whose surface is neither a
//! mapped layer surface nor a visible view, so a private never-mapped
//! `wl_surface` no longer inhibits anything. The surface comes from GDK
//! (`gdk4-wayland`), and the protocol objects are created on GDK's own
//! connection through a guest backend — see `AGENTS.md` §10 for the lifetime
//! rules (create only after the window is mapped and painted; never send
//! requests for a surface that may already be gone).
//!
//! Only the pieces the config actually uses are implemented: the click toggle
//! and the optional `timeout` countdown. `dynamic-timeouts`, `signal` and
//! `wait-for-activity` are intentionally not ported yet.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gdk4_wayland::prelude::WaylandSurfaceExtManual;
use gtk::prelude::*;
use tracing::{debug, warn};
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::wp::idle_inhibit::zv1::client::zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1;
use wayland_protocols::wp::idle_inhibit::zv1::client::zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1;

use waybar_core::format::{Args, FmtArg};
use waybar_core::widgets::attach_single_click;
use waybar_core::{Module, ModuleInit, Registry, timer};

use crate::label::LabelModule;

/// Inhibitor state shared by every `idle_inhibitor` module, mirroring
/// upstream's process-wide `IdleInhibitor::status` static.
static STATUS: AtomicBool = AtomicBool::new(false);

/// Whether the first module of the process has already taken `start-activated`
/// into account. Kept apart from [`INSTANCES`] because that registry drains when
/// the last bar goes away (monitor unplug), and a hotplug must not re-apply the
/// config default over the shared status.
static STATUS_INITIALISED: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// Every live module instance, so a toggle (or a timeout) updates all bars.
    /// Entries are removed in `Drop`; the GTK widget refs are deliberately
    /// strong, but the module and the window share the same owner (the bar),
    /// and the entry goes away with the module.
    static INSTANCES: RefCell<Vec<Instance>> = const { RefCell::new(Vec::new()) };
}

/// The dispatch state for the guest connection built on GDK's `wl_display`.
struct WaylandState;

impl Dispatch<WlRegistry, GlobalListContents> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

wayland_client::delegate_noop!(WaylandState: ZwpIdleInhibitManagerV1);
wayland_client::delegate_noop!(WaylandState: ZwpIdleInhibitorV1);

/// Protocol objects created on the bar's surface.
///
/// The connection is a guest backend wrapping GDK's `wl_display`: dropping it
/// must never close the display. The manager and the queue live as long as the
/// surface is realized; only the inhibitor is created and destroyed on toggles.
/// The inhibitor proxy is never destroyed on drop when the surface may already
/// be gone — the server cleans it up with the surface.
struct Wayland {
    conn: Connection,
    /// Scanner-generated proxies have no `Drop`, so the registry object would
    /// leak on GDK's connection if it went out of scope right after `bind`.
    /// Held (and released in `Drop` via `wl_fixes` where available) so it lives
    /// exactly as long as this connection.
    globals: Option<GlobalList>,
    /// Kept alive because the queue handle below belongs to it. Idle-inhibit
    /// objects emit no events, but draining it after each toggle recycles
    /// `delete_id` events instead of buffering them forever.
    queue: EventQueue<WaylandState>,
    qh: QueueHandle<WaylandState>,
    manager: ZwpIdleInhibitManagerV1,
    /// The surface the inhibitor was created on, kept to compare on toggles.
    inhibitor: Option<(WlSurface, ZwpIdleInhibitorV1)>,
}

/// The bar's mapped Wayland surface, if the window is realized.
fn bar_surface(window: &gtk::ApplicationWindow) -> Option<WlSurface> {
    let surface = window.surface()?;
    let surface = surface.downcast::<gdk4_wayland::WaylandSurface>().ok()?;
    surface.wl_surface()
}

impl Wayland {
    fn connect(window: &gtk::ApplicationWindow) -> Option<Self> {
        let Some(wl_surface) = bar_surface(window) else {
            warn!("idle_inhibitor: bar has no wl_surface");
            return None;
        };
        let Some(backend) = wl_surface.backend().upgrade() else {
            warn!("idle_inhibitor: GDK Wayland backend is gone");
            return None;
        };

        let conn = Connection::from_backend(backend);
        let (globals, queue) = match registry_queue_init::<WaylandState>(&conn) {
            Ok(pair) => pair,
            Err(err) => {
                warn!("idle_inhibitor: cannot query Wayland globals: {err}");
                return None;
            }
        };
        let qh = queue.handle();
        let manager: ZwpIdleInhibitManagerV1 = match globals.bind(&qh, 1..=1, ()) {
            Ok(manager) => manager,
            Err(err) => {
                warn!("idle_inhibitor: idle-inhibit protocol unavailable: {err}");
                return None;
            }
        };
        debug!("idle_inhibitor: attached to the bar surface");

        Some(Wayland {
            conn,
            globals: Some(globals),
            queue,
            qh,
            manager,
            inhibitor: None,
        })
    }

    /// Create the inhibitor on the current bar surface, or destroy it.
    fn set(&mut self, active: bool, window: &gtk::ApplicationWindow) {
        if active {
            let Some(surface) = bar_surface(window) else {
                debug!("idle_inhibitor: bar surface is not available");
                return;
            };
            if let Some((current, _)) = &self.inhibitor
                && current.id() == surface.id()
            {
                return;
            }
            // The old surface is gone; do not send `destroy` on it.
            self.inhibitor = None;
            let inhibitor = self.manager.create_inhibitor(&surface, &self.qh, ());
            self.inhibitor = Some((surface, inhibitor));
        } else if let Some((surface, inhibitor)) = self.inhibitor.take() {
            // `is_alive()` is useless for GDK's own proxies (the sys backend
            // only tracks liveness of Rust-created objects), so ask the window
            // instead: the inhibitor may only be destroyed while the surface it
            // was created on is still the window's current, realized surface.
            if let Some(current) = bar_surface(window)
                && current.id() == surface.id()
            {
                inhibitor.destroy();
            }
        }
        let _ = self.conn.flush();
        // Recycle `delete_id` for destroyed proxies; never blocks.
        let _ = self.queue.dispatch_pending(&mut WaylandState);
    }
}

impl Drop for Wayland {
    fn drop(&mut self) {
        // The inhibitor belongs to the surface and may outlive us if the window
        // is being torn down: never send requests for it here.
        self.inhibitor = None;
        // The manager is display-global, so it is safe to release explicitly.
        self.manager.destroy();
        // Bounded by `wl_fixes`: without it the registry cannot be destroyed
        // without closing the connection, so it stays with GDK's display.
        if let Some(globals) = self.globals.take() {
            globals.destroy();
        }
        let _ = self.conn.flush();
    }
}

/// Mutable module state, shared with the click handler, the window hooks and
/// the countdown timer.
struct Shared {
    wayland: Option<Wayland>,
    activated: bool,
    timeout_minutes: f64,
    /// When the current activation runs out (mirrors `deactivationTime`).
    deactivation: Instant,
    /// The per-minute countdown; removed when the module is dropped.
    timer: Option<gtk::glib::SourceId>,
    /// One-shot after `map`: sway must have seen the surface commit before the
    /// inhibitor is created, otherwise it caches "inactive" and never rechecks.
    deferred: Option<gtk::glib::SourceId>,
}

impl Shared {
    /// Show or hide the inhibitor without touching the global status.
    fn apply(&mut self, active: bool, window: &gtk::ApplicationWindow, inner: &LabelModule) {
        self.activated = active;
        if active {
            self.deactivation =
                Instant::now() + Duration::from_secs_f64(self.timeout_minutes.max(0.0) * 60.0);
            self.ensure_inhibitor(window);
        } else {
            self.cancel_deferred();
            if let Some(wayland) = self.wayland.as_mut() {
                wayland.set(false, window);
            }
        }
        render(inner, self);
    }

    fn cancel_deferred(&mut self) {
        if let Some(source) = self.deferred.take() {
            source.remove();
        }
    }

    /// Create the inhibitor if needed; the window must be mapped, otherwise
    /// sway would consider the layer surface inactive.
    fn ensure_inhibitor(&mut self, window: &gtk::ApplicationWindow) {
        if !window.is_mapped() {
            debug!("idle_inhibitor: waiting for the bar surface to map");
            return;
        }
        if self.wayland.is_none() {
            self.wayland = Wayland::connect(window);
        }
        if let Some(wayland) = self.wayland.as_mut() {
            wayland.set(true, window);
        }
    }

    fn timeleft(&self) -> i64 {
        remaining_minutes(self.deactivation, Instant::now())
    }
}

/// A live module instance: used to keep every bar's label and inhibitor in sync
/// with the process-wide [`STATUS`].
#[derive(Clone)]
struct Instance {
    shared: Rc<RefCell<Shared>>,
    inner: LabelModule,
    window: gtk::ApplicationWindow,
}

impl Instance {
    fn apply(&self, active: bool) {
        self.shared
            .borrow_mut()
            .apply(active, &self.window, &self.inner);
    }
}

/// Whole minutes until `deactivation`, truncating toward zero like upstream's
/// `(deactivationTime - time(nullptr)) / 60`.
fn remaining_minutes(deactivation: Instant, now: Instant) -> i64 {
    let seconds = if deactivation >= now {
        (deactivation - now).as_secs_f64()
    } else {
        -((now - deactivation).as_secs_f64())
    };
    (seconds / 60.0) as i64
}

/// Set the global status and update every module instance. Must run on the GTK
/// main thread (all callers do).
fn set_status(active: bool) {
    STATUS.store(active, Ordering::Relaxed);
    debug!(
        "idle_inhibitor: {}",
        if active { "activated" } else { "deactivated" }
    );
    let instances = INSTANCES.with(|list| list.borrow().clone());
    for instance in instances {
        instance.apply(active);
    }
}

/// Defer creating the inhibitor until GTK has painted and committed the mapped
/// bar surface. Creating it directly from the `map` signal races sway: it may
/// inspect the inhibitor before it has seen the surface as mapped and cache
/// "inactive" without rechecking (layer-surface maps do not always produce a
/// transaction that would trigger `sway_idle_inhibit_v1_check_active`).
fn schedule_ensure(shared: &Rc<RefCell<Shared>>, window: &gtk::ApplicationWindow) {
    shared.borrow_mut().cancel_deferred();
    let timer_state = shared.clone();
    let timer_window = window.clone();
    let source = gtk::glib::timeout_add_local_once(Duration::from_millis(150), move || {
        let mut state = timer_state.borrow_mut();
        state.deferred = None;
        if state.activated {
            state.ensure_inhibitor(&timer_window);
        }
    });
    shared.borrow_mut().deferred = Some(source);
}

struct IdleInhibitor {
    inner: LabelModule,
    shared: Rc<RefCell<Shared>>,
    window: gtk::ApplicationWindow,
}

impl Module for IdleInhibitor {
    fn widget(&self) -> gtk::Widget {
        self.inner.widget()
    }

    fn start(&self) {
        let inner = self.inner.clone();
        let shared = self.shared.clone();
        let window = self.window.clone();

        // `start-activated` is honoured once per process, by the first module,
        // like upstream; later instances (including bars re-created after a
        // hotplug that dropped every bar) follow the process-wide status.
        let first = !STATUS_INITIALISED.swap(true, Ordering::Relaxed);
        if first
            && let Some(start) = inner
                .config()
                .get("start-activated")
                .and_then(|v| v.as_bool())
        {
            STATUS.store(start, Ordering::Relaxed);
        }

        shared.borrow_mut().timeout_minutes = inner.option_f64("timeout", 0.0);
        let status = STATUS.load(Ordering::Relaxed);
        if first {
            set_status(status);
        } else {
            // Follow the process-wide status without resetting other bars'
            // countdowns.
            shared.borrow_mut().apply(status, &window, &inner);
        }

        // Left click toggles the inhibitor. `attach_actions` still runs any
        // configured `on-click*` command independently.
        attach_single_click(&inner.widget(), inner.config(), 1, move |_| {
            set_status(!STATUS.load(Ordering::Relaxed));
        });

        // The inhibitor can only live on a mapped layer surface, and sway must
        // have processed the surface commit first, so defer to the next frame.
        let map_state = shared.clone();
        window.connect_map(move |window| {
            if map_state.borrow().activated {
                schedule_ensure(&map_state, window);
            }
        });

        let unmap_state = shared.clone();
        window.connect_unmap(move |window| {
            let mut state = unmap_state.borrow_mut();
            state.cancel_deferred();
            if let Some(wayland) = state.wayland.as_mut() {
                wayland.set(false, window);
            }
        });

        // The surface is released on unrealize; on destroy it may already be
        // gone. Drop the connection in both cases without touching the
        // inhibitor: the server cleans it up with the surface.
        let unrealize_state = shared.clone();
        window.connect_unrealize(move |_| {
            let mut state = unrealize_state.borrow_mut();
            state.cancel_deferred();
            state.wayland = None;
        });

        let destroy_state = shared.clone();
        window.connect_destroy(move |_| {
            let mut state = destroy_state.borrow_mut();
            state.cancel_deferred();
            state.wayland = None;
        });

        // Per-minute countdown: deactivate when the timeout runs out. The
        // timer keeps running for the module's lifetime and is removed in
        // `Drop`.
        let timer_state = shared.clone();
        let timer_inner = inner.clone();
        let timer = timer::every_seconds(60, move || {
            let expired = {
                let state = timer_state.borrow();
                state.activated
                    && state.timeout_minutes > 0.0
                    && state.deactivation <= Instant::now()
            };
            if expired {
                debug!("idle_inhibitor: deactivating by timeout");
                set_status(false);
            } else {
                let state = timer_state.borrow();
                if state.activated {
                    render(&timer_inner, &state);
                }
            }
        });
        shared.borrow_mut().timer = Some(timer);
    }
}

impl Drop for IdleInhibitor {
    fn drop(&mut self) {
        {
            let mut state = self.shared.borrow_mut();
            state.cancel_deferred();
            if let Some(timer) = state.timer.take() {
                timer.remove();
            }
            // The window is still owned by the module here, so the surface is
            // either mapped or merely unmapped; destroying the inhibitor now is
            // safe (the `unmap`/`destroy` hooks already did it otherwise).
            if let Some(wayland) = state.wayland.as_mut() {
                wayland.set(false, &self.window);
            }
        }
        // The module may be dropped from the app's own thread-local teardown,
        // i.e. after `INSTANCES` has already been destroyed (see AGENTS.md §10),
        // so a failed lookup must not panic here.
        let _ = INSTANCES.try_with(|list| {
            list.borrow_mut()
                .retain(|instance| !Rc::ptr_eq(&instance.shared, &self.shared));
        });
    }
}

fn render(inner: &LabelModule, state: &Shared) {
    let status = if state.activated {
        "activated"
    } else {
        "deactivated"
    };
    inner.set_class("activated", state.activated);
    inner.set_class("deactivated", !state.activated);

    let icon = inner.get_icon(0, &[status], 0);
    let mut args = Args::new();
    args.insert("status".into(), FmtArg::from(status));
    args.insert("timeout".into(), FmtArg::Float(state.timeout_minutes));
    args.insert("timeleft".into(), FmtArg::Int(state.timeleft()));
    args.insert("icon".into(), FmtArg::from(icon));

    let format = inner.resolve_format("{status}", status);
    inner.set_markup(&inner.render(&format, &args));
    let tooltip = inner.resolve_tooltip_format("{status}", status);
    inner.set_tooltip(&inner.render(&tooltip, &args));
    inner.set_visible(true);
}

pub fn register(reg: &mut Registry) {
    reg.register("idle_inhibitor", |init: &ModuleInit| {
        let inner =
            LabelModule::new("idle_inhibitor", &init.id, &init.config).with_context(&init.name);
        let shared = Rc::new(RefCell::new(Shared {
            wayland: None,
            activated: false,
            timeout_minutes: 0.0,
            deactivation: Instant::now(),
            timer: None,
            deferred: None,
        }));

        INSTANCES.with(|list| {
            list.borrow_mut().push(Instance {
                shared: shared.clone(),
                inner: inner.clone(),
                window: init.window.clone(),
            });
        });

        Ok(Box::new(IdleInhibitor {
            inner,
            shared,
            window: init.window.clone(),
        }))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remaining_minutes_truncates_toward_zero() {
        let now = Instant::now();
        assert_eq!(remaining_minutes(now, now), 0);
        assert_eq!(remaining_minutes(now + Duration::from_secs(90), now), 1);
        assert_eq!(remaining_minutes(now + Duration::from_secs(119), now), 1);
        assert_eq!(remaining_minutes(now + Duration::from_secs(120), now), 2);
        assert_eq!(remaining_minutes(now - Duration::from_secs(30), now), 0);
        assert_eq!(remaining_minutes(now - Duration::from_secs(61), now), -1);
    }
}
