//! `network` — current connection state, driven by NetworkManager.
//!
//! State comes from `nmrs` (NetworkManager over D-Bus): the active connection
//! supplies the SSID/BSSID/signal, the device supplies the address, link speed
//! and frequency. D-Bus signals refresh the module immediately and a timer
//! refreshes the signal strength and the `/proc/net/dev` bandwidth counters.
//!
//! Upstream Waybar derives the same values from netlink/nl80211; the fields
//! that need a scan (`{rxBitrate}`/`{txBitrate}`) are approximated from the
//! active access point's maximum rate.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use nmrs::{ActiveConnection, Device, DeviceState, MonitorHandle, NetworkManager};
use serde_json::Value;
use tracing::{debug, warn};

use waybar_core::bridge;
use waybar_core::format::{Args, FmtArg, Pow};
use waybar_core::widgets::attach_single_click;
use waybar_core::{Module, ModuleInit, Registry};

use crate::label::LabelModule;
use crate::sysinfo::net as netinfo;

const DEFAULT_FORMAT: &str = "{ifname}";
const NETDEV_FILE: &str = "/proc/net/dev";
const ROUTE_FILE: &str = "/proc/net/route";

/// Address family used for `{ipaddr}`.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Family {
    Ipv4,
    Ipv6,
    Ipv4And6,
}

/// Parsed, static module configuration.
#[derive(Clone, Debug)]
struct NetConfig {
    interface: Option<String>,
    rfkill: bool,
    family: Family,
    interval: u64,
    want_bitrate: bool,
}

impl NetConfig {
    fn parse(config: &Value) -> Self {
        let family = match config.get("family").and_then(|v| v.as_str()) {
            Some("ipv6") => Family::Ipv6,
            Some("ipv4_6") => Family::Ipv4And6,
            _ => Family::Ipv4,
        };
        NetConfig {
            interface: config
                .get("interface")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            rfkill: config
                .get("rfkill")
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
            family,
            interval: config
                .get("interval")
                .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
                .filter(|secs| *secs > 0)
                .unwrap_or(60),
            want_bitrate: config_uses(config, "rxBitrate") || config_uses(config, "txBitrate"),
        }
    }
}

/// Whether any string option references the `{key...}` placeholder.
fn config_uses(config: &Value, key: &str) -> bool {
    let needle = format!("{{{key}");
    config.as_object().is_some_and(|object| {
        object
            .values()
            .any(|v| v.as_str().is_some_and(|s| s.contains(&needle)))
    })
}

/// A plain, `Send` snapshot of the current connection.
#[derive(Clone, Debug, Default)]
struct NetState {
    ifname: String,
    state: String,
    wireless: bool,
    essid: String,
    bssid: String,
    ipaddr: String,
    cidr: u32,
    netmask: String,
    ipaddr6: String,
    cidr6: u32,
    netmask6: String,
    gwaddr: String,
    signal_dbm: i32,
    signal: u8,
    signal_app: String,
    frequency_ghz: f64,
    link_speed_mbps: u64,
    rx_bitrate: f64,
    tx_bitrate: f64,
    bandwidth_down: u64,
    bandwidth_up: u64,
}

/// Main-thread UI state.
struct Ui {
    data: NetState,
    state_class: Option<String>,
    alt: bool,
    family: Family,
}

struct Network {
    /// Shared so the click handler can use `Rc::downgrade`.
    inner: Rc<LabelModule>,
    ui: Rc<RefCell<Ui>>,
    config: Value,
    stop_tx: async_channel::Sender<()>,
    stop_rx: RefCell<Option<async_channel::Receiver<()>>>,
}

impl Drop for Network {
    fn drop(&mut self) {
        let _ = self.stop_tx.try_send(());
    }
}

impl Module for Network {
    fn widget(&self) -> gtk::Widget {
        self.inner.widget()
    }

    fn start(&self) {
        let (tx, rx) = bridge::channel::<NetState>();
        if let Some(stop) = self.stop_rx.borrow_mut().take() {
            let config = self.config.clone();
            bridge::spawn(worker(config, tx, stop));
        }

        // `format-alt` toggles on the configured button (left by default).
        if let Some(button) = alt_click_button(&self.config) {
            let ui = self.ui.clone();
            let inner = Rc::downgrade(&self.inner);
            attach_single_click(&self.inner.widget(), &self.config, button, move |_| {
                let Some(inner) = inner.upgrade() else {
                    return;
                };
                let mut ui = ui.borrow_mut();
                ui.alt = !ui.alt;
                render(&inner, &mut ui);
            });
        }

        let inner = self.inner.clone();
        let ui = self.ui.clone();
        bridge::on_main(rx, move |state| {
            let mut ui = ui.borrow_mut();
            ui.data = state;
            render(&inner, &mut ui);
        });
    }
}

// --- worker -------------------------------------------------------------

const RETRY: Duration = Duration::from_secs(5);

async fn worker(
    config: Value,
    tx: async_channel::Sender<NetState>,
    stop: async_channel::Receiver<()>,
) {
    let parsed = NetConfig::parse(&config);
    let mut bandwidth = Bandwidth::new(parsed.interval);
    let mut warned = false;
    loop {
        match NetworkManager::new().await {
            Ok(nm) => {
                if run_session(&nm, &parsed, &mut bandwidth, &tx, &stop, &mut warned).await {
                    return;
                }
                if warned {
                    debug!("network: NetworkManager session ended, reconnecting");
                } else {
                    warned = true;
                    warn!("network: NetworkManager session ended, reconnecting");
                }
            }
            Err(err) if warned => debug!("network: cannot connect to NetworkManager: {err}"),
            Err(err) => {
                warned = true;
                warn!("network: cannot connect to NetworkManager: {err}");
            }
        }
        let _ = tx.send(NetState::default()).await;
        if wait_or_stop(RETRY, &stop).await {
            return;
        }
    }
}

async fn run_session(
    nm: &NetworkManager,
    parsed: &NetConfig,
    bandwidth: &mut Bandwidth,
    tx: &async_channel::Sender<NetState>,
    stop: &async_channel::Receiver<()>,
    warned: &mut bool,
) -> bool {
    refresh(nm, parsed, bandwidth, true, tx).await;

    let (event_tx, event_rx) = async_channel::bounded::<()>(1);
    let network_tx = event_tx.clone();
    let network = match nm
        .monitor_network_changes(move || {
            let _ = network_tx.try_send(());
        })
        .await
    {
        Ok(handle) => handle,
        Err(err) => {
            if *warned {
                debug!("network: cannot subscribe to NetworkManager events: {err}");
            } else {
                *warned = true;
                warn!("network: cannot subscribe to NetworkManager events: {err}");
            }
            return false;
        }
    };
    let device = match nm
        .monitor_device_changes(move || {
            let _ = event_tx.try_send(());
        })
        .await
    {
        Ok(handle) => handle,
        Err(err) => {
            network.shutdown();
            if *warned {
                debug!("network: cannot subscribe to NetworkManager events: {err}");
            } else {
                *warned = true;
                warn!("network: cannot subscribe to NetworkManager events: {err}");
            }
            return false;
        }
    };
    let monitors: [MonitorHandle; 2] = [network, device];
    *warned = false;

    let mut ticker = tokio::time::interval(Duration::from_secs(parsed.interval));
    ticker.tick().await;

    let stopped = loop {
        tokio::select! {
            _ = stop.recv() => break true,
            item = event_rx.recv() => match item {
                Ok(()) => refresh(nm, parsed, bandwidth, false, tx).await,
                Err(_) => break false,
            },
            _ = ticker.tick() => {
                refresh(nm, parsed, bandwidth, true, tx).await;
            }
        }
    };

    for monitor in monitors {
        if let Err(err) = monitor.stop().await {
            debug!("network: monitor shutdown failed: {err}");
        }
    }
    stopped
}

async fn wait_or_stop(dur: Duration, stop: &async_channel::Receiver<()>) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(dur) => false,
        _ = stop.recv() => true,
    }
}

async fn refresh(
    nm: &NetworkManager,
    parsed: &NetConfig,
    bandwidth: &mut Bandwidth,
    sample_bandwidth: bool,
    tx: &async_channel::Sender<NetState>,
) {
    let devices = match nm.list_devices().await {
        Ok(devices) => devices,
        Err(err) => {
            debug!("network: cannot list devices: {err}");
            let _ = tx.send(NetState::default()).await;
            return;
        }
    };
    let active = match nm.list_active_connections().await {
        Ok(active) => active,
        Err(err) => {
            debug!("network: cannot list active connections: {err}");
            let _ = tx.send(NetState::default()).await;
            return;
        }
    };
    let route = std::fs::read_to_string(ROUTE_FILE)
        .ok()
        .and_then(|content| netinfo::parse_default_route(&content));

    let mut state = NetState::default();
    if let Some(device) = select_device(
        &devices,
        parsed,
        route.as_ref().map(|(iface, _)| iface.as_str()),
    ) {
        fill_from_device(&mut state, device, &active);
        if state.wireless {
            if parsed.rfkill && state.state == "disconnected" && radio_off(nm).await {
                state.state = "disabled".to_string();
            }
            if parsed.want_bitrate && state.state == "wifi" {
                fill_bitrate(nm, &mut state).await;
            }
        }
        if let Some((iface, gateway)) = &route
            && iface == &state.ifname
        {
            state.gwaddr = gateway.clone();
        }
    } else {
        state.state = "disconnected".to_string();
        if parsed.rfkill && devices.iter().any(|device| device.is_wireless()) && radio_off(nm).await
        {
            state.state = "disabled".to_string();
        }
    }

    let (down, up) = bandwidth.sample(sample_bandwidth, &state.ifname);
    state.bandwidth_down = down;
    state.bandwidth_up = up;

    debug!(
        "network: {} state={} ip={}/{} essid={}",
        state.ifname, state.state, state.ipaddr, state.cidr, state.essid
    );
    let _ = tx.send(state).await;
}

async fn radio_off(nm: &NetworkManager) -> bool {
    nm.wifi_state().await.is_ok_and(|radio| !radio.enabled)
}

/// Pick the interface to display: an explicit `interface` match wins, then the
/// default-route interface, then the first activated wired/wireless device.
fn select_device<'a>(
    devices: &'a [Device],
    parsed: &NetConfig,
    route_iface: Option<&str>,
) -> Option<&'a Device> {
    if let Some(pattern) = &parsed.interface {
        return devices
            .iter()
            .find(|device| wildcard_match(pattern, &device.interface));
    }
    if let Some(route_iface) = route_iface
        && let Some(device) = devices
            .iter()
            .find(|device| device.interface == route_iface)
    {
        return Some(device);
    }
    devices.iter().find(|device| {
        device.state == DeviceState::Activated
            && !device.is_loopback()
            && (device.is_wireless() || device.is_wired())
    })
}

fn fill_from_device(state: &mut NetState, device: &Device, active: &[ActiveConnection]) {
    state.ifname = device.interface.clone();
    state.wireless = device.is_wireless();

    if let Some((ip, cidr)) = device.ip4_address.as_deref().and_then(netinfo::parse_cidr) {
        state.ipaddr = ip;
        state.cidr = cidr;
        state.netmask = netinfo::netmask_from_cidr(cidr);
    }
    if let Some((ip, cidr)) = device.ip6_address.as_deref().and_then(netinfo::parse_cidr) {
        state.ipaddr6 = ip;
        state.cidr6 = cidr;
        state.netmask6 = netinfo::netmask6_from_cidr(cidr);
    }
    if let Some(frequency) = device.frequency.filter(|frequency| *frequency > 0) {
        state.frequency_ghz = f64::from(frequency) / 1000.0;
    }
    state.link_speed_mbps = u64::from(device.speed_mbps.unwrap_or(0));

    for connection in active {
        if let ActiveConnection::Wifi(wifi) = connection
            && wifi.interface.as_deref() == Some(device.interface.as_str())
        {
            state.essid = wifi.ssid.clone();
            state.bssid = wifi.bssid.clone().unwrap_or_default();
            state.signal = wifi.strength.unwrap_or(0);
        }
    }
    if state.signal > 0 {
        state.signal_dbm = signal_to_dbm(state.signal);
        state.signal_app = netinfo::signal_strength_app(state.signal_dbm).to_string();
    }

    // A device with carrier up may still be waiting for an address, which
    // upstream reports as `linked`. Treat the pre-activation IP states as
    // "carrier up" so the linked/ethernet/wifi split matches.
    let carrier = matches!(
        device.state,
        DeviceState::Activated
            | DeviceState::Config
            | DeviceState::IpConfig
            | DeviceState::IpCheck
            | DeviceState::Secondaries
    );
    state.state = if !carrier {
        "disconnected"
    } else if state.ipaddr.is_empty() && state.ipaddr6.is_empty() {
        "linked"
    } else if state.wireless {
        "wifi"
    } else {
        "ethernet"
    }
    .to_string();
}

/// Inverts NetworkManager's linear mapping of -100..=-50 dBm onto 0..=100 %.
fn signal_to_dbm(strength: u8) -> i32 {
    i32::from(strength) / 2 - 100
}

async fn fill_bitrate(nm: &NetworkManager, state: &mut NetState) {
    let Ok(points) = nm.list_access_points(Some(&state.ifname)).await else {
        return;
    };
    if let Some(ap) = points.into_iter().find(|ap| ap.is_active) {
        let bits = f64::from(ap.max_bitrate_kbps) * 1000.0;
        state.rx_bitrate = bits;
        state.tx_bitrate = bits;
    }
}

/// Sliding bandwidth sampler mirroring upstream's elapsed-time guard.
struct Bandwidth {
    interval: u64,
    ifname: String,
    last_time: Instant,
    last_rx: u64,
    last_tx: u64,
    prev_down: u64,
    prev_up: u64,
    ready: bool,
}

impl Bandwidth {
    fn new(interval: u64) -> Self {
        Bandwidth {
            interval,
            ifname: String::new(),
            last_time: Instant::now(),
            last_rx: 0,
            last_tx: 0,
            prev_down: 0,
            prev_up: 0,
            ready: false,
        }
    }

    fn sample(&mut self, allow: bool, ifname: &str) -> (u64, u64) {
        if ifname != self.ifname {
            self.ifname = ifname.to_string();
            self.ready = false;
            self.prev_down = 0;
            self.prev_up = 0;
        }
        if ifname.is_empty() || !allow {
            return (self.prev_down, self.prev_up);
        }
        let now = Instant::now();
        let Some((rx, tx)) = read_netdev(ifname) else {
            return (self.prev_down, self.prev_up);
        };
        if !self.ready {
            self.last_rx = rx;
            self.last_tx = tx;
            self.last_time = now;
            self.ready = true;
            return (0, 0);
        }

        let elapsed = now.duration_since(self.last_time).as_secs_f64();
        let min_elapsed = self.interval as f64 * 0.5;
        if elapsed >= min_elapsed && elapsed > 0.0 {
            let down = rx.saturating_sub(self.last_rx);
            let up = tx.saturating_sub(self.last_tx);
            self.last_rx = rx;
            self.last_tx = tx;
            self.last_time = now;
            self.prev_down = (down as f64 / elapsed) as u64;
            self.prev_up = (up as f64 / elapsed) as u64;
        }
        (self.prev_down, self.prev_up)
    }
}

fn read_netdev(ifname: &str) -> Option<(u64, u64)> {
    let content = std::fs::read_to_string(NETDEV_FILE).ok()?;
    netinfo::parse_netdev(&content, ifname)
}

// --- rendering ----------------------------------------------------------

fn render(inner: &LabelModule, ui: &mut Ui) {
    let family = ui.family;
    let data = &ui.data;
    let threshold = if ui.alt || data.state != "wifi" {
        String::new()
    } else {
        inner.get_state(data.signal, false)
    };

    let format = if ui.alt {
        inner
            .config()
            .get("format-alt")
            .and_then(|v| v.as_str())
            .unwrap_or(DEFAULT_FORMAT)
            .to_string()
    } else {
        resolve_format(inner, &data.state, &threshold)
    };

    if !ui.alt {
        if let Some(previous) = ui.state_class.take() {
            inner.set_class(&previous, false);
        }
        if !data.state.is_empty() {
            inner.set_class(&data.state, true);
            ui.state_class = Some(data.state.clone());
        }
    }

    let args = build_args(inner, data, family);
    let text = inner.render(&format, &args);
    if text.is_empty() {
        inner.set_visible(false);
        return;
    }
    inner.set_markup(&text);

    let tooltip_format = if ui.alt {
        String::new()
    } else {
        resolve_tooltip_format(inner, &data.state, &threshold)
    };
    let tooltip = if tooltip_format.is_empty() {
        text.clone()
    } else {
        inner.render(&tooltip_format, &args)
    };
    inner.set_tooltip(&tooltip);
    inner.set_visible(true);
}

/// `format-<state>-<threshold>` -> `format-<state>` -> `format` -> default.
fn resolve_format(inner: &LabelModule, state: &str, threshold: &str) -> String {
    let config = inner.config();
    if !threshold.is_empty()
        && let Some(format) = config
            .get(format!("format-{state}-{threshold}"))
            .and_then(|v| v.as_str())
    {
        return format.to_string();
    }
    if !state.is_empty()
        && let Some(format) = config
            .get(format!("format-{state}"))
            .and_then(|v| v.as_str())
    {
        return format.to_string();
    }
    if let Some(format) = config.get("format").and_then(|v| v.as_str()) {
        return format.to_string();
    }
    DEFAULT_FORMAT.to_string()
}

/// `tooltip-format-<state>-<threshold>` -> `tooltip-format-<state>` ->
/// `tooltip-format` (empty means "use the rendered text").
fn resolve_tooltip_format(inner: &LabelModule, state: &str, threshold: &str) -> String {
    let config = inner.config();
    if !threshold.is_empty()
        && let Some(format) = config
            .get(format!("tooltip-format-{state}-{threshold}"))
            .and_then(|v| v.as_str())
    {
        return format.to_string();
    }
    if !state.is_empty()
        && let Some(format) = config
            .get(format!("tooltip-format-{state}"))
            .and_then(|v| v.as_str())
    {
        return format.to_string();
    }
    config
        .get("tooltip-format")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string()
}

fn final_ipaddr(data: &NetState, family: Family) -> String {
    match family {
        Family::Ipv4 => data.ipaddr.clone(),
        Family::Ipv6 => data.ipaddr6.clone(),
        Family::Ipv4And6 => [data.ipaddr.as_str(), data.ipaddr6.as_str()]
            .into_iter()
            .filter(|addr| !addr.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

fn build_args(inner: &LabelModule, data: &NetState, family: Family) -> Args {
    let icon = inner.get_icon(u16::from(data.signal), &[&data.state], 0);
    let down = data.bandwidth_down;
    let up = data.bandwidth_up;
    let total = down + up;

    let mut args = Args::new();
    args.insert("essid".into(), FmtArg::from(data.essid.clone()));
    args.insert("bssid".into(), FmtArg::from(data.bssid.clone()));
    args.insert("signaldBm".into(), FmtArg::Int(i64::from(data.signal_dbm)));
    args.insert("signalStrength".into(), FmtArg::Int(i64::from(data.signal)));
    args.insert(
        "signalStrengthApp".into(),
        FmtArg::from(data.signal_app.clone()),
    );
    args.insert("ifname".into(), FmtArg::from(data.ifname.clone()));
    args.insert("netmask".into(), FmtArg::from(data.netmask.clone()));
    args.insert("netmask6".into(), FmtArg::from(data.netmask6.clone()));
    args.insert("ipaddr".into(), FmtArg::from(final_ipaddr(data, family)));
    args.insert("gwaddr".into(), FmtArg::from(data.gwaddr.clone()));
    args.insert("cidr".into(), FmtArg::Int(i64::from(data.cidr)));
    args.insert("cidr6".into(), FmtArg::Int(i64::from(data.cidr6)));
    args.insert(
        "frequency".into(),
        FmtArg::from(format!("{:.1}", data.frequency_ghz)),
    );
    args.insert("icon".into(), FmtArg::from(icon));
    args.insert(
        "bandwidthDownBits".into(),
        FmtArg::Pow(Pow::new((down * 8) as i64, "b/s")),
    );
    args.insert(
        "bandwidthUpBits".into(),
        FmtArg::Pow(Pow::new((up * 8) as i64, "b/s")),
    );
    args.insert(
        "bandwidthTotalBits".into(),
        FmtArg::Pow(Pow::new((total * 8) as i64, "b/s")),
    );
    args.insert(
        "bandwidthDownOctets".into(),
        FmtArg::Pow(Pow::new(down as i64, "o/s")),
    );
    args.insert(
        "bandwidthUpOctets".into(),
        FmtArg::Pow(Pow::new(up as i64, "o/s")),
    );
    args.insert(
        "bandwidthTotalOctets".into(),
        FmtArg::Pow(Pow::new(total as i64, "o/s")),
    );
    args.insert(
        "bandwidthDownBytes".into(),
        FmtArg::Pow(Pow::new(down as i64, "B/s")),
    );
    args.insert(
        "bandwidthUpBytes".into(),
        FmtArg::Pow(Pow::new(up as i64, "B/s")),
    );
    args.insert(
        "bandwidthTotalBytes".into(),
        FmtArg::Pow(Pow::new(total as i64, "B/s")),
    );
    args.insert(
        "bandwidthDownBytesCompact".into(),
        FmtArg::Pow(Pow::new(down as i64, "B").min_pow_for_decimal(2)),
    );
    args.insert(
        "bandwidthUpBytesCompact".into(),
        FmtArg::Pow(Pow::new(up as i64, "B").min_pow_for_decimal(2)),
    );
    args.insert(
        "rxBitrate".into(),
        FmtArg::Pow(Pow::new(data.rx_bitrate as i64, "b/s")),
    );
    args.insert(
        "txBitrate".into(),
        FmtArg::Pow(Pow::new(data.tx_bitrate as i64, "b/s")),
    );
    args.insert(
        "linkSpeed".into(),
        FmtArg::Pow(Pow::new((data.link_speed_mbps * 1_000_000) as i64, "b/s").skip_decimal(true)),
    );
    args
}

/// The GTK button that toggles `format-alt`, mirroring `bar.cpp`'s
/// normalisation (left button when unset).
fn alt_click_button(config: &Value) -> Option<u32> {
    config.get("format-alt").and_then(|v| v.as_str())?;
    match config.get("format-alt-click") {
        Some(value) if value.is_u64() => value.as_u64().map(|button| button as u32),
        Some(Value::String(name)) => Some(match name.as_str() {
            "click-right" => 3,
            "click-middle" => 2,
            "click-backward" => 8,
            "click-forward" => 9,
            _ => 1,
        }),
        _ => Some(1),
    }
}

/// Glob matching with `*` and `?`, ported from upstream's `wildcardMatch`.
fn wildcard_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0usize, 0usize);
    let (mut fallback_p, mut fallback_t) = (None, 0usize);

    while t < text.len() {
        if p < pattern.len() && pattern[p] == '*' {
            fallback_p = Some(p);
            fallback_t = t;
            p += 1;
        } else if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if let Some(fallback) = fallback_p {
            p = fallback + 1;
            fallback_t += 1;
            t = fallback_t;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

pub fn register(reg: &mut Registry) {
    reg.register("network", |init: &ModuleInit| {
        let (stop_tx, stop_rx) = bridge::channel::<()>();
        Ok(Box::new(Network {
            inner: Rc::new(
                LabelModule::new("network", &init.id, &init.config).with_context(&init.name),
            ),
            ui: Rc::new(RefCell::new(Ui {
                data: NetState::default(),
                state_class: None,
                alt: false,
                family: NetConfig::parse(&init.config).family,
            })),
            config: init.config.clone(),
            stop_tx,
            stop_rx: RefCell::new(Some(stop_rx)),
        }))
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn wildcard_matches_like_upstream() {
        assert!(wildcard_match("wlan*", "wlan0"));
        assert!(wildcard_match("wl?n0", "wlan0"));
        assert!(wildcard_match("en*", "enp3s0"));
        assert!(wildcard_match("*", "anything"));
        assert!(wildcard_match("wlan0", "wlan0"));
        assert!(!wildcard_match("eth*", "wlan0"));
        assert!(!wildcard_match("wlan", "wlan0"));
        assert!(!wildcard_match("w?an0", "wlan00"));
    }

    #[test]
    fn alt_button_defaults_to_left() {
        assert_eq!(alt_click_button(&json!({})), None);
        assert_eq!(alt_click_button(&json!({"format-alt": "x"})), Some(1));
        assert_eq!(
            alt_click_button(&json!({"format-alt": "x", "format-alt-click": "click-right"})),
            Some(3)
        );
        assert_eq!(
            alt_click_button(&json!({"format-alt": "x", "format-alt-click": 2})),
            Some(2)
        );
    }

    #[test]
    fn detects_placeholder_use() {
        assert!(config_uses(&json!({"format": "{rxBitrate}"}), "rxBitrate"));
        assert!(!config_uses(&json!({"format": "{essid}"}), "rxBitrate"));
        assert!(config_uses(
            &json!({"tooltip-format-wifi": "tx {txBitrate}"}),
            "txBitrate"
        ));
    }

    #[test]
    fn family_selection() {
        let config = NetConfig::parse(&json!({"family": "ipv6", "interval": 10}));
        assert_eq!(config.family, Family::Ipv6);
        assert_eq!(config.interval, 10);
        let config = NetConfig::parse(&json!({"family": "ipv4_6"}));
        assert_eq!(config.family, Family::Ipv4And6);
        let config = NetConfig::parse(&json!({}));
        assert_eq!(config.family, Family::Ipv4);
        assert_eq!(config.interval, 60);
    }

    #[test]
    fn interval_accepts_numeric_strings() {
        assert_eq!(NetConfig::parse(&json!({"interval": "5"})).interval, 5);
        assert_eq!(NetConfig::parse(&json!({"interval": "0"})).interval, 60);
        assert_eq!(NetConfig::parse(&json!({"interval": "x"})).interval, 60);
    }

    #[test]
    fn signal_strength_maps_back_to_dbm() {
        assert_eq!(signal_to_dbm(100), -50);
        assert_eq!(signal_to_dbm(50), -75);
        assert_eq!(signal_to_dbm(1), -100);
    }

    #[test]
    fn final_ipaddr_skips_missing_family() {
        let data = NetState {
            ipaddr: "192.0.2.2".into(),
            ipaddr6: String::new(),
            ..NetState::default()
        };
        assert_eq!(final_ipaddr(&data, Family::Ipv4And6), "192.0.2.2");
        assert_eq!(final_ipaddr(&data, Family::Ipv6), "");

        let data = NetState {
            ipaddr: "192.0.2.2".into(),
            ipaddr6: "2001:db8::2".into(),
            ..NetState::default()
        };
        assert_eq!(
            final_ipaddr(&data, Family::Ipv4And6),
            "192.0.2.2\n2001:db8::2"
        );
    }

    #[test]
    fn bandwidth_resets_on_interface_change() {
        let mut bandwidth = Bandwidth::new(60);
        bandwidth.ifname = "eth0".into();
        bandwidth.ready = true;
        bandwidth.prev_down = 10;
        bandwidth.prev_up = 20;

        assert_eq!(bandwidth.sample(false, "wlan0"), (0, 0));
        assert_eq!(bandwidth.ifname, "wlan0");
        assert!(!bandwidth.ready);
    }
}
