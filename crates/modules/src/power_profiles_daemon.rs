//! `power-profiles-daemon` — show and cycle the active power profile.
//!
//! Talks to `net.hadess.PowerProfiles` on the system bus through a `zbus`
//! proxy: reads `ActiveProfile`/`Profiles`, listens for `ActiveProfile`
//! changes, and writes the property when the module is clicked. The active
//! profile name is also applied as a CSS class, matching upstream.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use futures_lite::StreamExt;
use futures_lite::future::poll_once;
use tracing::{debug, warn};

use waybar_core::bridge;
use waybar_core::format::{Args, FmtArg};
use waybar_core::widgets::attach_single_click;
use waybar_core::{Module, ModuleInit, Registry};

use crate::label::LabelModule;

/// Delay before rebuilding the D-Bus session after a failure.
const RETRY: Duration = Duration::from_secs(2);

/// Upper bound for one D-Bus round trip. Without it a daemon that keeps the
/// socket open but never replies would stall the worker forever.
const CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// Well-known name of the daemon; mirrors the proxy's `default_service`.
const SERVICE: &str = "net.hadess.PowerProfiles";

#[zbus::proxy(
    interface = "net.hadess.PowerProfiles",
    default_service = "net.hadess.PowerProfiles",
    default_path = "/net/hadess/PowerProfiles"
)]
trait PowerProfiles {
    #[zbus(property)]
    fn active_profile(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn set_active_profile(&self, active_profile: &str) -> zbus::Result<()>;

    #[zbus(property)]
    fn profiles(&self) -> zbus::Result<Vec<HashMap<String, String>>>;
}

/// One entry of the `Profiles` property.
#[derive(Clone, Debug, Default, PartialEq)]
struct ProfileInfo {
    name: String,
    driver: String,
    cpu_driver: String,
    platform_driver: String,
}

/// A snapshot sent from the worker to the main thread.
#[derive(Clone, Debug, Default)]
struct ProfileState {
    connected: bool,
    active: ProfileInfo,
    profiles: Vec<ProfileInfo>,
}

/// A request from the main thread to the worker.
#[derive(Clone, Debug)]
enum Cmd {
    Set(String),
}

/// Main-thread UI state: the last snapshot plus the applied CSS class.
#[derive(Default)]
struct Ui {
    data: ProfileState,
    class: Option<String>,
}

struct PowerProfilesDaemon {
    /// Shared so the click handler can use `Rc::downgrade`.
    inner: Rc<LabelModule>,
    ui: Rc<RefCell<Ui>>,
    cmd_tx: async_channel::Sender<Cmd>,
    cmd_rx: RefCell<Option<async_channel::Receiver<Cmd>>>,
    stop_tx: async_channel::Sender<()>,
    stop_rx: RefCell<Option<async_channel::Receiver<()>>>,
}

impl Drop for PowerProfilesDaemon {
    fn drop(&mut self) {
        let _ = self.stop_tx.try_send(());
    }
}

impl Module for PowerProfilesDaemon {
    fn widget(&self) -> gtk::Widget {
        self.inner.widget()
    }

    fn start(&self) {
        let (state_tx, state_rx) = bridge::channel::<ProfileState>();
        let cmd_rx = self.cmd_rx.borrow_mut().take();

        if let (Some(cmd_rx), Some(stop_rx)) = (cmd_rx, self.stop_rx.borrow_mut().take()) {
            bridge::spawn(worker(state_tx, cmd_rx, stop_rx));
        }

        // Left click cycles forward, any other button cycles backward. The label
        // is advanced optimistically so a quick second click computes the next
        // target from the new profile, not the stale one.
        let inner = Rc::downgrade(&self.inner);
        let ui = self.ui.clone();
        let cmd_tx = self.cmd_tx.clone();
        attach_single_click(
            &self.inner.widget(),
            self.inner.config(),
            0,
            move |button| {
                let Some(inner) = inner.upgrade() else {
                    return;
                };
                let mut ui = ui.borrow_mut();
                if !ui.data.connected {
                    return;
                }
                let Some(next) =
                    next_profile_index(&ui.data.profiles, &ui.data.active.name, button)
                else {
                    return;
                };
                let target = ui.data.profiles[next].clone();
                let name = target.name.clone();
                ui.data.active = target;
                render(&inner, &mut ui);
                let _ = cmd_tx.try_send(Cmd::Set(name));
            },
        );

        let inner = self.inner.clone();
        let ui = self.ui.clone();
        bridge::on_main(state_rx, move |state| {
            let mut ui = ui.borrow_mut();
            ui.data = state;
            render(&inner, &mut ui);
        });
    }
}

async fn worker(
    state_tx: async_channel::Sender<ProfileState>,
    cmd_rx: async_channel::Receiver<Cmd>,
    stop: async_channel::Receiver<()>,
) {
    let mut warned = false;
    loop {
        // The bus connection and its owner watch outlive individual daemon
        // sessions: while the daemon is absent a retry only asks the bus for the
        // name, instead of reconnecting and rebuilding a property-cached proxy
        // whose failed initial `GetAll` makes zbus log a WARN on every attempt.
        let (conn, mut owner_changes) = match connect(&stop, &mut warned).await {
            Ok(connected) => connected,
            Err(err) if err.stopped() => return,
            Err(_) => {
                let _ = state_tx.send(ProfileState::default()).await;
                if wait_or_stop(RETRY, &stop).await {
                    return;
                }
                continue;
            }
        };

        loop {
            if session(
                &conn,
                &mut owner_changes,
                &state_tx,
                &cmd_rx,
                &stop,
                &mut warned,
            )
            .await
            {
                return;
            }
            // Keep the module hidden while the daemon is unreachable.
            let _ = state_tx.send(ProfileState::default()).await;
            if conn.is_closed() {
                break;
            }
            // The bus announces when the name gets an owner again; `RETRY` stays
            // as a safety net for a service that still has to be activated.
            if wait_for_owner(&mut owner_changes, &stop).await {
                return;
            }
        }

        // The connection itself is gone; back off before rebuilding it.
        if wait_or_stop(RETRY, &stop).await {
            return;
        }
    }
}

/// Open the system bus and arm the daemon owner watch, keeping both for all
/// following daemon sessions.
async fn connect(
    stop: &async_channel::Receiver<()>,
    warned: &mut bool,
) -> Result<(zbus::Connection, zbus::proxy::OwnerChangedStream<'static>), CallError<zbus::Error>> {
    let builder = match zbus::connection::Builder::system() {
        Ok(builder) => builder.method_timeout(CALL_TIMEOUT),
        Err(err) => {
            report(
                warned,
                format_args!("cannot connect to the system bus: {err}"),
            );
            return Err(CallError::Failed(err));
        }
    };
    let conn = match call(builder.build(), stop).await {
        Ok(conn) => conn,
        Err(err) => {
            if !err.stopped() {
                report(
                    warned,
                    format_args!("cannot connect to the system bus: {err}"),
                );
            }
            return Err(err);
        }
    };
    match call(owner_watch(&conn), stop).await {
        Ok(watch) => Ok((conn, watch)),
        Err(err) => {
            if !err.stopped() {
                report(warned, format_args!("cannot watch the bus owner: {err}"));
            }
            Err(err)
        }
    }
}

/// Watch the daemon's well-known name for owner changes.
async fn owner_watch(
    conn: &zbus::Connection,
) -> zbus::Result<zbus::proxy::OwnerChangedStream<'static>> {
    let proxy = PowerProfilesProxy::new(conn).await?;
    proxy.inner().receive_owner_changed().await
}

/// Wait for the bus to report a new daemon owner, or for `RETRY` as a safety
/// net. Returns `true` when the module is dropped meanwhile.
async fn wait_for_owner(
    owner_changes: &mut zbus::proxy::OwnerChangedStream<'static>,
    stop: &async_channel::Receiver<()>,
) -> bool {
    tokio::select! {
        _ = stop.recv() => true,
        event = owner_changes.next() => {
            debug!("power-profiles-daemon: bus owner changed while disconnected: {event:?}");
            false
        }
        _ = tokio::time::sleep(RETRY) => false,
    }
}

/// Make sure the daemon is running. `GetNameOwner` never activates a service,
/// so when the name has no owner ask the bus to start it.
async fn ensure_daemon(conn: &zbus::Connection) -> zbus::Result<()> {
    let dbus = zbus::fdo::DBusProxy::new(conn).await?;
    let name: zbus::names::BusName<'_> = SERVICE.try_into()?;
    match dbus.get_name_owner(name).await {
        Ok(_) => Ok(()),
        Err(zbus::fdo::Error::NameHasNoOwner(_)) => {
            let name: zbus::names::WellKnownName<'_> = SERVICE.try_into()?;
            dbus.start_service_by_name(name, 0).await?;
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

/// One daemon session over the shared bus connection. Returns `true` when the
/// module is being dropped.
///
/// A new proxy is built for every session: zbus caches a failed initial
/// `GetAll` per proxy, which would otherwise make it fail forever.
async fn session(
    conn: &zbus::Connection,
    owner_changes: &mut zbus::proxy::OwnerChangedStream<'static>,
    state_tx: &async_channel::Sender<ProfileState>,
    cmd_rx: &async_channel::Receiver<Cmd>,
    stop: &async_channel::Receiver<()>,
    warned: &mut bool,
) -> bool {
    // Reading a property while nobody owns the name builds a property cache
    // whose failed `GetAll` makes zbus log a WARN on every retry, so ask the bus
    // about the owner first and activate the service explicitly.
    match call(ensure_daemon(conn), stop).await {
        Ok(()) => {}
        Err(err) if err.stopped() => return true,
        Err(err) => {
            report(warned, format_args!("cannot start the daemon: {err}"));
            return false;
        }
    }

    let proxy = match call(PowerProfilesProxy::new(conn), stop).await {
        Ok(proxy) => proxy,
        Err(err) if err.stopped() => return true,
        Err(err) => {
            report(warned, format_args!("cannot create proxy: {err}"));
            return false;
        }
    };

    let mut active_changes = proxy.receive_active_profile_changed().await;
    let mut profile_changes = proxy.receive_profiles_changed().await;

    let mut profiles = match call(fetch_profiles(&proxy), stop).await {
        Ok(profiles) => profiles,
        Err(err) if err.stopped() => return true,
        Err(err) => {
            report(warned, format_args!("cannot read profiles: {err}"));
            return false;
        }
    };
    let active = match call(proxy.active_profile(), stop).await {
        Ok(active) => active,
        Err(err) if err.stopped() => return true,
        Err(err) => {
            report(
                warned,
                format_args!("cannot read the active profile: {err}"),
            );
            return false;
        }
    };

    // The owner watch is armed before the daemon is activated, so the
    // `NameOwnerChanged` for its activation is already queued on
    // `owner_changes`. Drop events that only report the owner we just read
    // from: otherwise the first loop iteration would mistake the activation
    // for a replacement and hide the module for `RETRY`. A real replacement
    // while reading ends the session.
    let owner = match call(name_owner(conn, &proxy), stop).await {
        Ok(owner) => owner,
        Err(err) if err.stopped() => return true,
        Err(err) => {
            report(warned, format_args!("cannot read the bus owner: {err}"));
            return false;
        }
    };
    while let Some(event) = poll_once(owner_changes.next()).await {
        match event {
            Some(Some(event_owner)) if event_owner.as_str() == owner.as_str() => {}
            _ => {
                debug!("power-profiles-daemon: bus owner changed while connecting");
                return false;
            }
        }
    }

    *warned = false;
    debug!("power-profiles-daemon: connected, active profile `{active}`");
    if state_tx.send(make_state(&profiles, &active)).await.is_err() {
        return true;
    }

    loop {
        tokio::select! {
            _ = stop.recv() => return true,
            cmd = cmd_rx.recv() => match cmd {
                Ok(Cmd::Set(name)) => {
                    match call(proxy.set_active_profile(&name), stop).await {
                        Ok(()) => {}
                        Err(err) if err.stopped() => return true,
                        Err(err) => {
                            warn!("power-profiles-daemon: cannot set `{name}`: {err}");
                            // Undo the optimistic update if the daemon still reports
                            // the old profile.
                            match call(proxy.active_profile(), stop).await {
                                Ok(active) => {
                                    if state_tx
                                        .send(make_state(&profiles, &active))
                                        .await
                                        .is_err()
                                    {
                                        return true;
                                    }
                                }
                                Err(err) if err.stopped() => return true,
                                Err(err) => debug!(
                                    "power-profiles-daemon: cannot read the active profile: {err}"
                                ),
                            }
                        }
                    }
                }
                // The module is gone; its sender was dropped with it.
                Err(_) => return true,
            },
            // The daemon went away or was replaced. Rebuild the session so the
            // new instance gets a fresh property cache.
            owner = owner_changes.next() => {
                debug!("power-profiles-daemon: bus owner changed: {owner:?}");
                return false;
            },
            change = active_changes.next() => {
                if change.is_none() {
                    return false;
                }
                // A failed read keeps the last shown state; the next change retries.
                match call(proxy.active_profile(), stop).await {
                    Ok(active) => {
                        if state_tx.send(make_state(&profiles, &active)).await.is_err() {
                            return true;
                        }
                    }
                    Err(err) if err.stopped() => return true,
                    Err(err) => debug!("power-profiles-daemon: cannot read the active profile: {err}"),
                }
            },
            change = profile_changes.next() => {
                if change.is_none() {
                    return false;
                }
                match call(fetch_profiles(&proxy), stop).await {
                    Ok(list) => profiles = list,
                    Err(err) if err.stopped() => return true,
                    Err(err) => {
                        debug!("power-profiles-daemon: cannot read profiles: {err}");
                        continue;
                    }
                }
                match call(proxy.active_profile(), stop).await {
                    Ok(active) => {
                        if state_tx.send(make_state(&profiles, &active)).await.is_err() {
                            return true;
                        }
                    }
                    Err(err) if err.stopped() => return true,
                    Err(err) => debug!("power-profiles-daemon: cannot read the active profile: {err}"),
                }
            },
        }
    }
}

/// Log a session failure: loudly the first time, quietly while retrying.
fn report(warned: &mut bool, msg: std::fmt::Arguments<'_>) {
    if *warned {
        debug!("power-profiles-daemon: {msg}");
    } else {
        *warned = true;
        warn!("power-profiles-daemon: {msg}");
    }
}

/// Wait for `dur`, returning `true` when the module is dropped meanwhile.
async fn wait_or_stop(dur: Duration, stop: &async_channel::Receiver<()>) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(dur) => false,
        _ = stop.recv() => true,
    }
}

/// Outcome of a D-Bus call that must not outlive the module.
enum CallError<E> {
    /// The module was dropped while the call was in flight.
    Stopped,
    /// The call did not finish within [`CALL_TIMEOUT`].
    Timeout,
    /// The call itself failed.
    Failed(E),
}

impl<E> CallError<E> {
    fn stopped(&self) -> bool {
        matches!(self, Self::Stopped)
    }
}

impl<E: std::fmt::Display> std::fmt::Display for CallError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stopped => f.write_str("the module was dropped"),
            Self::Timeout => write!(f, "the call timed out after {} s", CALL_TIMEOUT.as_secs()),
            Self::Failed(err) => err.fmt(f),
        }
    }
}

/// Await one D-Bus call without letting it outlive the module or hang forever.
async fn call<T, E, F>(fut: F, stop: &async_channel::Receiver<()>) -> Result<T, CallError<E>>
where
    F: std::future::Future<Output = Result<T, E>>,
{
    tokio::select! {
        _ = stop.recv() => Err(CallError::Stopped),
        res = tokio::time::timeout(CALL_TIMEOUT, fut) => match res {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(err)) => Err(CallError::Failed(err)),
            Err(_) => Err(CallError::Timeout),
        },
    }
}

/// The unique bus name that currently owns the daemon's well-known name.
async fn name_owner(
    conn: &zbus::Connection,
    proxy: &PowerProfilesProxy<'_>,
) -> zbus::fdo::Result<zbus::names::OwnedUniqueName> {
    let dbus = zbus::fdo::DBusProxy::new(conn).await?;
    dbus.get_name_owner(proxy.inner().destination().clone())
        .await
}

async fn fetch_profiles(proxy: &PowerProfilesProxy<'_>) -> zbus::Result<Vec<ProfileInfo>> {
    let raw = proxy.profiles().await?;
    Ok(parse_profiles(&raw))
}

/// Decode `Profiles`, dropping entries without a name (they cannot be selected).
fn parse_profiles(raw: &[HashMap<String, String>]) -> Vec<ProfileInfo> {
    raw.iter()
        .map(parse_profile)
        .filter(|profile| !profile.name.is_empty())
        .collect()
}

fn make_state(profiles: &[ProfileInfo], active: &str) -> ProfileState {
    ProfileState {
        connected: true,
        active: resolve_active(profiles, active),
        profiles: profiles.to_vec(),
    }
}

/// `ActiveProfile` is authoritative; if it is missing from `Profiles` (the two
/// are read at different times), show it with `Unavailable` drivers.
fn resolve_active(profiles: &[ProfileInfo], active: &str) -> ProfileInfo {
    if active.is_empty() {
        return ProfileInfo::default();
    }
    match profiles.iter().find(|profile| profile.name == active) {
        Some(profile) => profile.clone(),
        None => ProfileInfo {
            name: active.to_string(),
            driver: "Unavailable".to_string(),
            cpu_driver: "Unavailable".to_string(),
            platform_driver: "Unavailable".to_string(),
        },
    }
}

/// Index of the profile a click switches to.
///
/// An active profile that `Profiles` does not list (the deliberate
/// `resolve_active` fallback) has no position, so a forward click starts at the
/// first entry and a backward click at the last, instead of skipping the first
/// entry via an accidental index of 0. `None` when there is nothing to cycle.
fn next_profile_index(profiles: &[ProfileInfo], active: &str, button: u32) -> Option<usize> {
    let len = profiles.len();
    if len == 0 {
        return None;
    }
    let forward = button == 1;
    Some(
        match profiles.iter().position(|profile| profile.name == active) {
            Some(index) if forward => (index + 1) % len,
            Some(index) => (index + len - 1) % len,
            None if forward => 0,
            None => len - 1,
        },
    )
}

/// Decode one `Profiles` entry, applying upstream's driver fallbacks.
fn parse_profile(raw: &HashMap<String, String>) -> ProfileInfo {
    let get = |key: &str| raw.get(key).cloned().unwrap_or_default();
    let name = get("Profile");
    let mut driver = get("Driver");
    let mut cpu_driver = get("CpuDriver");
    let mut platform_driver = get("PlatformDriver");

    // Older daemons only expose a single `Driver`; newer ones split it.
    if cpu_driver.is_empty() {
        cpu_driver = driver.clone();
    }
    if platform_driver.is_empty() {
        platform_driver = driver.clone();
    }
    if driver.is_empty() {
        driver = cpu_driver.clone();
    }
    if driver.is_empty() {
        driver = "Unavailable".to_string();
        cpu_driver = "Unavailable".to_string();
        platform_driver = "Unavailable".to_string();
    }

    ProfileInfo {
        name,
        driver,
        cpu_driver,
        platform_driver,
    }
}

fn render(inner: &LabelModule, ui: &mut Ui) {
    let profile = &ui.data.active;
    if !ui.data.connected || profile.name.is_empty() {
        if let Some(previous) = ui.class.take() {
            inner.set_class(&previous, false);
        }
        inner.set_visible(false);
        return;
    }

    if let Some(previous) = ui.class.take() {
        inner.set_class(&previous, false);
    }
    inner.set_class(&profile.name, true);
    ui.class = Some(profile.name.clone());

    let icon = inner.get_icon(0, &[profile.name.as_str()], 0);
    let mut args = Args::new();
    args.insert("profile".into(), FmtArg::from(profile.name.clone()));
    args.insert("driver".into(), FmtArg::from(profile.driver.clone()));
    args.insert(
        "cpu_driver".into(),
        FmtArg::from(profile.cpu_driver.clone()),
    );
    args.insert(
        "platform_driver".into(),
        FmtArg::from(profile.platform_driver.clone()),
    );
    args.insert("icon".into(), FmtArg::from(icon));

    let format = inner.resolve_format("{icon}", "");
    inner.set_markup(&inner.render(&format, &args));

    let default_tooltip =
        "Power profile: {profile}\nCPU driver: {cpu_driver}\nPlatform driver: {platform_driver}";
    let tooltip = inner.resolve_tooltip_format(default_tooltip, "");
    inner.set_tooltip(&inner.render(&tooltip, &args));
    inner.set_visible(true);
}

pub fn register(reg: &mut Registry) {
    reg.register("power-profiles-daemon", |init: &ModuleInit| {
        let (cmd_tx, cmd_rx) = bridge::channel::<Cmd>();
        let (stop_tx, stop_rx) = bridge::channel::<()>();
        Ok(Box::new(PowerProfilesDaemon {
            inner: Rc::new(
                LabelModule::new("power-profiles-daemon", &init.id, &init.config)
                    .with_context(&init.name),
            ),
            ui: Rc::new(RefCell::new(Ui::default())),
            cmd_tx,
            cmd_rx: RefCell::new(Some(cmd_rx)),
            stop_tx,
            stop_rx: RefCell::new(Some(stop_rx)),
        }))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn profiles() -> Vec<ProfileInfo> {
        vec![
            parse_profile(&raw(&[("Profile", "balanced")])),
            parse_profile(&raw(&[("Profile", "performance")])),
        ]
    }

    #[test]
    fn parses_modern_split_drivers() {
        let profile = parse_profile(&raw(&[
            ("Profile", "balanced"),
            ("CpuDriver", "intel_pstate"),
            ("PlatformDriver", "placeholder"),
        ]));
        assert_eq!(profile.name, "balanced");
        assert_eq!(profile.driver, "intel_pstate");
        assert_eq!(profile.cpu_driver, "intel_pstate");
        assert_eq!(profile.platform_driver, "placeholder");
    }

    #[test]
    fn falls_back_to_legacy_driver() {
        let profile = parse_profile(&raw(&[("Profile", "power-saver"), ("Driver", "legacy")]));
        assert_eq!(profile.cpu_driver, "legacy");
        assert_eq!(profile.platform_driver, "legacy");
        assert_eq!(profile.driver, "legacy");
    }

    #[test]
    fn missing_driver_is_unavailable() {
        let profile = parse_profile(&raw(&[("Profile", "performance")]));
        assert_eq!(profile.driver, "Unavailable");
        assert_eq!(profile.cpu_driver, "Unavailable");
        assert_eq!(profile.platform_driver, "Unavailable");
    }

    #[test]
    fn resolves_active_profile() {
        let profiles = profiles();
        assert_eq!(resolve_active(&profiles, "performance").name, "performance");
        assert_eq!(resolve_active(&[], "balanced").name, "balanced");
        assert_eq!(resolve_active(&[], "").name, "");
    }

    #[test]
    fn keeps_unknown_active_profile_visible() {
        let profile = resolve_active(&profiles(), "power-saver");
        assert_eq!(profile.name, "power-saver");
        assert_eq!(profile.driver, "Unavailable");
    }

    #[test]
    fn state_lists_profiles_in_daemon_order() {
        let state = make_state(&profiles(), "performance");
        assert!(state.connected);
        assert_eq!(state.active.name, "performance");
        let names: Vec<_> = state.profiles.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["balanced", "performance"]);
        assert_eq!(state.profiles[1].driver, "Unavailable");
    }

    #[test]
    fn skips_nameless_profiles() {
        let raw_entries = [
            raw(&[("Profile", "balanced")]),
            raw(&[("Driver", "legacy")]),
        ];
        let parsed = parse_profiles(&raw_entries);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "balanced");
    }

    #[test]
    fn click_cycles_around_known_active_profile() {
        let profiles = profiles();
        assert_eq!(next_profile_index(&profiles, "balanced", 1), Some(1));
        assert_eq!(next_profile_index(&profiles, "performance", 1), Some(0));
        assert_eq!(next_profile_index(&profiles, "balanced", 3), Some(1));
        assert_eq!(next_profile_index(&profiles, "performance", 3), Some(0));
    }

    #[test]
    fn click_from_unknown_active_profile_does_not_skip_the_first() {
        let profiles = profiles();
        assert_eq!(next_profile_index(&profiles, "power-saver", 1), Some(0));
        assert_eq!(next_profile_index(&profiles, "power-saver", 3), Some(1));
    }

    #[test]
    fn click_without_profiles_has_no_target() {
        assert_eq!(next_profile_index(&[], "balanced", 1), None);
        assert_eq!(next_profile_index(&[], "balanced", 3), None);
    }
}
