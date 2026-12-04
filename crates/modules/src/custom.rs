//! `custom/*` — script-driven labels.
//!
//! Supports waybar's three execution modes (continuous line stream, interval,
//! signal) and both `return-type` formats (`raw` and `json`).

use std::cell::RefCell;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

use gtk::prelude::*;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tracing::{error, warn};

use waybar_core::bridge;
use waybar_core::format::{self as fmt, Args, FmtArg};
use waybar_core::{Module, ModuleInit, Registry};

use crate::label::LabelModule;

/// A raw command result, copied for delivery to the main thread.
#[derive(Clone, Debug, PartialEq)]
struct Output {
    exit_code: i32,
    out: String,
}

/// The parsed output the label is rendered from.
#[derive(Clone, Debug, Default, PartialEq)]
struct Parsed {
    text: String,
    alt: String,
    tooltip: String,
    classes: Vec<String>,
    percentage: i64,
}

/// How the script should be driven.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    Continuous,
    /// `once` runs a single time and then waits for refresh events.
    Interval {
        once: bool,
    },
    Signal {
        signal: i32,
    },
    None,
}

struct Custom {
    inner: LabelModule,
    script_name: String,
    output_name: String,
    refresh_tx: async_channel::Sender<()>,
    refresh_rx: RefCell<Option<async_channel::Receiver<()>>>,
    /// Fired when the module is dropped so the worker stops respawning scripts.
    stop_tx: async_channel::Sender<()>,
    stop_rx: RefCell<Option<async_channel::Receiver<()>>>,
    /// Process group of the currently running script, or 0 when none.
    pgid: Arc<AtomicI32>,
}

impl Module for Custom {
    fn widget(&self) -> gtk::Widget {
        self.inner.widget()
    }

    fn start(&self) {
        let config = self.inner.config().clone();
        let (tx, rx) = async_channel::bounded::<Output>(1);
        let refresh_rx = self.refresh_rx.borrow_mut().take();
        let stop_rx = self.stop_rx.borrow_mut().take();
        let pgid = Arc::clone(&self.pgid);

        {
            let config = config.clone();
            let output_name = self.output_name.clone();
            let script_name = self.script_name.clone();
            bridge::spawn(async move {
                worker(
                    config,
                    output_name,
                    script_name,
                    tx,
                    refresh_rx,
                    stop_rx,
                    pgid,
                )
                .await;
            });
        }

        let applied: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let update_config = config.clone();
        let inner = self.inner.clone();
        bridge::on_main(rx, move |output| {
            update(&inner, &update_config, &applied, output)
        });

        // A continuous script emits on its own, so click/scroll has nothing to
        // re-trigger; installing the gesture would only fill a channel the
        // worker never drains.
        if matches!(detect_mode(&config), Mode::Continuous) {
            return;
        }

        // `exec-on-event` (default true): re-run on click/scroll.
        if config
            .get("exec-on-event")
            .and_then(|v| v.as_bool())
            .unwrap_or(true)
        {
            let widget = self.inner.widget();
            let tx = self.refresh_tx.clone();
            let gesture = gtk::GestureClick::new();
            gesture.set_button(0);
            gesture.connect_pressed(move |_, _, _, _| {
                let _ = tx.try_send(());
            });
            widget.add_controller(gesture);

            let tx = self.refresh_tx.clone();
            let scroll =
                gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::BOTH_AXES);
            scroll.connect_scroll(move |_, _, _| {
                let _ = tx.try_send(());
                gtk::glib::Propagation::Proceed
            });
            widget.add_controller(scroll);
        }
    }
}

impl Drop for Custom {
    fn drop(&mut self) {
        // Stop the worker from respawning scripts and kill the running group.
        let _ = self.stop_tx.try_send(());
        kill_group(self.pgid.load(Ordering::SeqCst), libc::SIGTERM);
    }
}

// --- workers ------------------------------------------------------------

/// Forward an output to the GUI without letting a fast script outrun it.
///
/// The channel is bounded to one item and `force_send` evicts the stale value,
/// so the module always renders the freshest line and memory stays flat.
fn publish(tx: &async_channel::Sender<Output>, output: Output) {
    let _ = tx.force_send(output);
}

async fn worker(
    config: Value,
    output_name: String,
    script_name: String,
    tx: async_channel::Sender<Output>,
    refresh: Option<async_channel::Receiver<()>>,
    stop: Option<async_channel::Receiver<()>>,
    pgid: Arc<AtomicI32>,
) {
    let mut refresh = refresh;
    match detect_mode(&config) {
        Mode::Continuous => loop {
            run_continuous(&config, &output_name, &script_name, &tx, &stop, &pgid).await;
            if stopped(&stop) {
                break;
            }
            let restart = config
                .get("restart-interval")
                .and_then(parse_interval_secs)
                .unwrap_or(0.0);
            if restart <= 0.0 {
                break;
            }
            if sleep_or_stop(Duration::from_secs_f64(restart), &stop).await {
                break;
            }
        },
        Mode::Interval { once } => loop {
            if stopped(&stop) {
                break;
            }
            let output = run_once(&config, &output_name, &pgid, &stop).await;
            publish(&tx, output);
            match (&mut refresh, once) {
                (Some(rx), true) => {
                    tokio::select! {
                        _ = rx.recv() => {}
                        _ = wait_stop(&stop) => break,
                    }
                }
                (Some(rx), false) => {
                    let secs = interval_secs(&config);
                    let sleep = tokio::time::sleep(Duration::from_secs_f64(secs));
                    tokio::pin!(sleep);
                    tokio::select! {
                        _ = sleep => {}
                        _ = rx.recv() => {}
                        _ = wait_stop(&stop) => break,
                    }
                }
                (None, true) => break,
                (None, false) => {
                    if sleep_or_stop(Duration::from_secs_f64(interval_secs(&config)), &stop).await {
                        break;
                    }
                }
            }
        },
        Mode::Signal { signal } => {
            let mut stream = signal_stream(signal);
            loop {
                match (&mut stream, &mut refresh) {
                    (Some(stream), Some(rx)) => {
                        tokio::select! {
                            _ = stream.recv() => {}
                            _ = rx.recv() => {}
                            _ = wait_stop(&stop) => break,
                        }
                    }
                    (Some(stream), None) => {
                        tokio::select! {
                            _ = stream.recv() => {}
                            _ = wait_stop(&stop) => break,
                        }
                    }
                    (None, Some(rx)) => {
                        tokio::select! {
                            _ = rx.recv() => {}
                            _ = wait_stop(&stop) => break,
                        }
                    }
                    (None, None) => break,
                }
                if stopped(&stop) {
                    break;
                }
                let output = run_once(&config, &output_name, &pgid, &stop).await;
                publish(&tx, output);
            }
        }
        Mode::None => {
            // Nothing to run: hide the module.
            publish(
                &tx,
                Output {
                    exit_code: 1,
                    out: String::new(),
                },
            );
        }
    }
}

/// True once the module has been dropped (stop channel delivered or closed).
fn stopped(stop: &Option<async_channel::Receiver<()>>) -> bool {
    match stop {
        None => false,
        Some(rx) => !matches!(rx.try_recv(), Err(async_channel::TryRecvError::Empty)),
    }
}

/// Resolve when the module is dropped; never, if no channel is wired.
async fn wait_stop(stop: &Option<async_channel::Receiver<()>>) {
    match stop {
        Some(rx) => {
            let _ = rx.recv().await;
        }
        None => std::future::pending::<()>().await,
    }
}

/// Sleep for `dur`, returning `true` if the module was dropped first.
async fn sleep_or_stop(dur: Duration, stop: &Option<async_channel::Receiver<()>>) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(dur) => false,
        _ = wait_stop(stop) => true,
    }
}

/// Send `signal` to a child's process group.
fn kill_group(pgid: i32, signal: i32) {
    if pgid > 0 {
        // SAFETY: a negated pgid addresses the whole group; a failure (the
        // group already gone) is intentionally ignored.
        unsafe {
            libc::kill(-pgid, signal);
        }
    }
}

/// Decide how the script is driven, mirroring upstream's constructor.
fn detect_mode(config: &Value) -> Mode {
    let has_interval = config.get("interval").is_some_and(|v| !v.is_null());
    let has_restart = config.get("restart-interval").is_some_and(|v| !v.is_null());
    if let Some(signal) = config.get("signal").and_then(|v| v.as_i64())
        && !has_interval
        && !has_restart
    {
        return Mode::Signal {
            signal: signal as i32,
        };
    }
    if let Some(interval) = config.get("interval") {
        if interval.as_str() == Some("once") {
            return Mode::Interval { once: true };
        }
        if parse_interval_secs(interval).is_some_and(|secs| secs > 0.0) {
            return Mode::Interval { once: false };
        }
    }
    if config.get("exec").is_some_and(|v| v.is_string()) {
        return Mode::Continuous;
    }
    Mode::None
}

/// Parse an interval-like option, accepting JSON numbers and numeric strings
/// (matching `LabelModule::parse_interval`, so `"interval": "5"` behaves like
/// `"interval": 5` instead of silently degrading to continuous mode).
/// Upper bound for interval-like options (100 years). `Duration::from_secs_f64`
/// panics on `inf`, `NaN` or values beyond `u64::MAX` seconds, and a config can
/// supply any of those via a numeric string.
const MAX_INTERVAL_SECS: f64 = 100.0 * 365.0 * 24.0 * 60.0 * 60.0;

fn parse_interval_secs(value: &Value) -> Option<f64> {
    let secs = match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }?;
    (secs.is_finite() && secs <= MAX_INTERVAL_SECS).then_some(secs)
}

fn interval_secs(config: &Value) -> f64 {
    config
        .get("interval")
        .and_then(parse_interval_secs)
        .filter(|secs| *secs > 0.0)
        .unwrap_or(1.0)
}

fn signal_stream(signal: i32) -> Option<tokio::signal::unix::Signal> {
    // glibc's SIGRTMIN is 34; waybar uses SIGRTMIN + `signal`.
    let raw = if signal < 0 {
        None
    } else {
        34i32.checked_add(signal)
    };
    let Some(raw) = raw else {
        warn!("custom: invalid signal number {signal}");
        return None;
    };
    match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::from_raw(raw)) {
        Ok(stream) => Some(stream),
        Err(err) => {
            warn!("custom: cannot listen for signal {raw}: {err}");
            None
        }
    }
}

/// Build a `/bin/sh -c` command with waybar's child environment.
fn shell(command: &str, output_name: &str) -> Command {
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c").arg(command).kill_on_drop(true);
    // Run in a fresh process group so a Ctrl-C aimed at the bar's foreground
    // group does not reach the script, and ask the kernel to `SIGTERM` it if
    // the bar dies (so the direct shell is not orphaned by an abrupt exit).
    // Descendants forked by the shell are not covered when the bar is killed
    // without `Drop`; the normal teardown kills the whole process group.
    #[cfg(target_os = "linux")]
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    cmd.process_group(0);
    if !output_name.is_empty() {
        cmd.env("WAYBAR_OUTPUT_NAME", output_name);
    }
    cmd
}

/// Run a command to completion, tracking its process group for `kill_group`.
async fn run_capture(
    cmd: &mut Command,
    pgid: &AtomicI32,
    stop: &Option<async_channel::Receiver<()>>,
) -> std::io::Result<std::process::Output> {
    let child = cmd.stdout(std::process::Stdio::piped()).spawn()?;
    let group = if let Some(pid) = child.id() {
        let pid = pid as i32;
        pgid.store(pid, Ordering::SeqCst);
        pid
    } else {
        0
    };

    let mut wait = Box::pin(child.wait_with_output());
    // `Drop` may have raced with the spawn and missed this group; kill it now.
    let stopped_before_wait = stopped(stop);
    if stopped_before_wait {
        kill_group(group, libc::SIGTERM);
    }

    let output = if stopped_before_wait {
        wait_after_kill(&mut wait, group).await
    } else {
        tokio::select! {
            output = &mut wait => output,
            _ = wait_stop(stop) => wait_after_kill(&mut wait, group).await,
        }
    };
    pgid.store(0, Ordering::SeqCst);
    output
}

/// Terminate a child on module teardown: SIGTERM, then a bounded SIGKILL wait.
async fn wait_after_kill<F, T>(wait: &mut Pin<Box<F>>, group: i32) -> std::io::Result<T>
where
    F: Future<Output = std::io::Result<T>>,
{
    kill_group(group, libc::SIGTERM);
    match tokio::time::timeout(Duration::from_secs(1), wait.as_mut()).await {
        Ok(output) => output,
        Err(_) => {
            kill_group(group, libc::SIGKILL);
            // An escaped descendant may hold stdout open; bound the final wait.
            match tokio::time::timeout(Duration::from_secs(1), wait.as_mut()).await {
                Ok(output) => output,
                Err(_) => Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "child did not exit after SIGKILL",
                )),
            }
        }
    }
}

async fn run_once(
    config: &Value,
    output_name: &str,
    pgid: &AtomicI32,
    stop: &Option<async_channel::Receiver<()>>,
) -> Output {
    if let Some(exec_if) = config.get("exec-if").and_then(|v| v.as_str()) {
        match run_capture(&mut shell(exec_if, output_name), pgid, stop).await {
            Ok(output) if output.status.success() => {}
            Ok(output) => {
                return Output {
                    exit_code: output.status.code().unwrap_or(1),
                    out: String::new(),
                };
            }
            Err(err) => {
                warn!("custom: `exec-if` failed: {err}");
                return Output {
                    exit_code: 1,
                    out: String::new(),
                };
            }
        }
    }

    let Some(exec) = config.get("exec").and_then(|v| v.as_str()) else {
        return Output {
            exit_code: 0,
            out: String::new(),
        };
    };
    match run_capture(&mut shell(exec, output_name), pgid, stop).await {
        Ok(output) => Output {
            exit_code: output.status.code().unwrap_or(1),
            out: String::from_utf8_lossy(&output.stdout).into_owned(),
        },
        Err(err) => {
            error!("custom: cannot run `{exec}`: {err}");
            Output {
                exit_code: 1,
                out: String::new(),
            }
        }
    }
}

async fn run_continuous(
    config: &Value,
    output_name: &str,
    script_name: &str,
    tx: &async_channel::Sender<Output>,
    stop: &Option<async_channel::Receiver<()>>,
    pgid: &AtomicI32,
) {
    let Some(exec) = config.get("exec").and_then(|v| v.as_str()) else {
        return;
    };
    let mut child: Child = match shell(exec, output_name)
        .stdout(std::process::Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            error!("custom: cannot start `{script_name}`: {err}");
            publish(
                tx,
                Output {
                    exit_code: 1,
                    out: String::new(),
                },
            );
            return;
        }
    };
    if let Some(pid) = child.id() {
        pgid.store(pid as i32, Ordering::SeqCst);
    }

    let mut saw_stop = false;
    if let Some(stdout) = child.stdout.take() {
        let mut lines = BufReader::new(stdout).lines();
        loop {
            tokio::select! {
                line = lines.next_line() => match line {
                    Ok(Some(line)) => {
                        publish(
                            tx,
                            Output {
                                exit_code: 0,
                                out: line,
                            },
                        );
                    }
                    Ok(None) => break,
                    Err(err) => {
                        warn!("custom: reading `{script_name}` stdout failed: {err}");
                        break;
                    }
                },
                _ = wait_stop(stop) => {
                    saw_stop = true;
                    break;
                }
            }
        }
    }

    // The read loop may have consumed the stop message, so wait stop-aware anyway.
    let group = pgid.load(Ordering::SeqCst);
    let mut wait = Box::pin(child.wait());
    let status = if saw_stop || stopped(stop) {
        wait_after_kill(&mut wait, group).await
    } else {
        tokio::select! {
            status = &mut wait => status,
            _ = wait_stop(stop) => wait_after_kill(&mut wait, group).await,
        }
    };

    match status {
        Ok(status) => {
            let code = status.code().unwrap_or(1);
            // A non-zero exit after a drop is our own `kill_group`, not a crash.
            if code != 0 && !stopped(stop) {
                error!("custom: `{script_name}` stopped unexpectedly, is it endless?");
                publish(
                    tx,
                    Output {
                        exit_code: code,
                        out: String::new(),
                    },
                );
            }
        }
        Err(err) => warn!("custom: waiting for `{script_name}` failed: {err}"),
    }
    pgid.store(0, Ordering::SeqCst);
}

// --- parsing (unit-tested) ----------------------------------------------

fn escape_markup(text: &str) -> String {
    gtk::glib::markup_escape_text(text).to_string()
}

/// Parse a `return-type: raw` output (line 1 text, line 2 tooltip, line 3 class).
fn parse_raw(output: &str, escape: bool) -> Parsed {
    let mut parsed = Parsed::default();
    for (index, line) in output.lines().enumerate() {
        match index {
            0 => {
                if escape {
                    parsed.text = escape_markup(line);
                    parsed.tooltip = escape_markup(line);
                } else {
                    parsed.text = line.to_string();
                    parsed.tooltip = line.to_string();
                }
            }
            1 => {
                parsed.tooltip = if escape {
                    escape_markup(line)
                } else {
                    line.to_string()
                };
            }
            2 => parsed.classes.push(line.to_string()),
            _ => break,
        }
    }
    parsed
}

/// Parse the first line of a `return-type: json` output.
fn parse_json(output: &str, escape: bool) -> Parsed {
    let mut parsed = Parsed::default();
    let Some(line) = output.lines().next() else {
        return parsed;
    };
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        return parsed;
    };
    let field = |key: &str| value.get(key).and_then(|v| v.as_str()).unwrap_or("");
    let escape_field = |text: &str| {
        if escape {
            escape_markup(text)
        } else {
            text.to_string()
        }
    };
    parsed.text = escape_field(field("text"));
    parsed.alt = escape_field(field("alt"));
    parsed.tooltip = escape_field(field("tooltip"));

    if let Some(class) = value.get("class") {
        if let Some(class) = class.as_str() {
            parsed.classes.push(class.to_string());
        } else if let Some(classes) = class.as_array() {
            parsed.classes.extend(
                classes
                    .iter()
                    .filter_map(|c| c.as_str().map(str::to_string)),
            );
        }
    }

    if let Some(percentage) = value.get("percentage")
        && percentage.is_number()
    {
        parsed.percentage = percentage.as_f64().unwrap_or(0.0).round() as i64;
    }
    parsed
}

// --- main-thread update -------------------------------------------------

fn update(inner: &LabelModule, config: &Value, applied: &Rc<RefCell<Vec<String>>>, output: Output) {
    let has_exec = config.get("exec").is_some_and(|v| v.is_string())
        || config.get("exec-if").is_some_and(|v| v.is_string());
    if has_exec && (output.out.is_empty() || output.exit_code != 0) {
        inner.set_visible(false);
        return;
    }

    let escape = config
        .get("escape")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let parsed = if config.get("return-type").and_then(|v| v.as_str()) == Some("json") {
        parse_json(&output.out, escape)
    } else {
        parse_raw(&output.out, escape)
    };

    let icon = inner.get_icon(
        parsed.percentage.clamp(0, u16::MAX as i64) as u16,
        &[&parsed.alt],
        0,
    );
    let mut args = Args::new();
    fmt::insert_default(&mut args, parsed.text.clone());
    args.insert("text".into(), FmtArg::from(parsed.text.clone()));
    args.insert("alt".into(), FmtArg::from(parsed.alt.clone()));
    args.insert("icon".into(), FmtArg::from(icon));
    args.insert("percentage".into(), FmtArg::Int(parsed.percentage));
    args.insert("tooltip".into(), FmtArg::from(parsed.tooltip.clone()));

    let format = inner.resolve_format("{}", "");
    let rendered = inner.render(&format, &args);

    let hide_empty = config
        .get("hide-empty-text")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if (hide_empty && parsed.text.is_empty()) || rendered.is_empty() {
        inner.set_visible(false);
        return;
    }

    inner.set_markup(&rendered);
    tracing::trace!("custom: rendered `{}`", parsed.text);

    let tooltip = match config.get("tooltip-format").and_then(|v| v.as_str()) {
        Some(tooltip_format) => inner.render(tooltip_format, &args),
        None if parsed.text == parsed.tooltip => rendered.clone(),
        None => parsed.tooltip.clone(),
    };
    inner.set_tooltip(&tooltip);

    // Dynamic classes go on both the label and the wrapper box.
    let mut applied = applied.borrow_mut();
    for class in applied.iter() {
        inner.set_class(class, false);
        inner.set_box_class(class, false);
    }
    for class in &parsed.classes {
        inner.set_class(class, true);
        inner.set_box_class(class, true);
    }
    *applied = parsed.classes;
    inner.set_class("flat", true);
    inner.set_class("text-button", true);
    inner.set_class("module", true);

    inner.set_visible(true);
}

pub fn register(reg: &mut Registry) {
    reg.register("custom", |init: &ModuleInit| {
        if init.config.is_null() {
            warn!(
                "custom: no configuration for `{}`, element will be hidden",
                init.name
            );
        }
        let script_name = init
            .kind
            .strip_prefix("custom/")
            .unwrap_or(&init.kind)
            .to_string();
        let (refresh_tx, refresh_rx) = bridge::channel::<()>();
        let (stop_tx, stop_rx) = bridge::channel::<()>();

        Ok(Box::new(Custom {
            inner: LabelModule::new_icon_label(
                &format!("custom-{script_name}"),
                &init.id,
                &init.config,
            )
            .with_context(&init.name),
            script_name,
            output_name: init.output_name.clone(),
            refresh_tx,
            refresh_rx: RefCell::new(Some(refresh_rx)),
            stop_tx,
            stop_rx: RefCell::new(Some(stop_rx)),
            pgid: Arc::new(AtomicI32::new(0)),
        }))
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn detects_continuous_mode() {
        assert_eq!(detect_mode(&json!({"exec": "echo hi"})), Mode::Continuous);
    }

    #[test]
    fn detects_interval_and_signal() {
        assert_eq!(
            detect_mode(&json!({"exec": "x", "interval": 5})),
            Mode::Interval { once: false }
        );
        assert_eq!(
            detect_mode(&json!({"exec": "x", "interval": "once"})),
            Mode::Interval { once: true }
        );
        assert_eq!(
            detect_mode(&json!({"exec": "x", "signal": 5})),
            Mode::Signal { signal: 5 }
        );
        // An interval wins over a signal, like upstream.
        assert_eq!(
            detect_mode(&json!({"exec": "x", "signal": 5, "interval": 2})),
            Mode::Interval { once: false }
        );
    }

    #[test]
    fn numeric_string_interval_is_an_interval_not_continuous() {
        assert_eq!(
            detect_mode(&json!({"exec": "x", "interval": "5"})),
            Mode::Interval { once: false }
        );
        assert_eq!(interval_secs(&json!({"interval": "5"})), 5.0);
        assert_eq!(
            detect_mode(&json!({"exec": "x", "interval": "junk"})),
            Mode::Continuous
        );
    }

    #[test]
    fn rejects_non_finite_and_huge_intervals() {
        assert_eq!(parse_interval_secs(&json!("inf")), None);
        assert_eq!(parse_interval_secs(&json!("1e999")), None);
        assert_eq!(parse_interval_secs(&json!("1e30")), None);
        assert_eq!(parse_interval_secs(&json!("5")), Some(5.0));
        // Negative values mean "no periodic refresh", not an error.
        assert_eq!(parse_interval_secs(&json!(-1)), Some(-1.0));
    }

    #[test]
    fn parses_raw_lines() {
        let parsed = parse_raw("hello\nworld\nurgent\n", false);
        assert_eq!(parsed.text, "hello");
        assert_eq!(parsed.tooltip, "world");
        assert_eq!(parsed.classes, vec!["urgent"]);
    }

    #[test]
    fn raw_single_line_uses_text_for_tooltip() {
        let parsed = parse_raw("webcam\n", false);
        assert_eq!(parsed.text, "webcam");
        assert_eq!(parsed.tooltip, "webcam");
        assert!(parsed.classes.is_empty());
    }

    #[test]
    fn parses_json_line() {
        let parsed = parse_json(
            r#"{"text":"T","alt":"A","tooltip":"TT","class":["a","b"],"percentage":42.6}"#,
            false,
        );
        assert_eq!(parsed.text, "T");
        assert_eq!(parsed.alt, "A");
        assert_eq!(parsed.tooltip, "TT");
        assert_eq!(parsed.classes, vec!["a", "b"]);
        assert_eq!(parsed.percentage, 43);
    }

    #[test]
    fn escape_applies_to_text_and_tooltip() {
        let parsed = parse_raw("<b>", true);
        assert_eq!(parsed.text, "&lt;b&gt;");
        assert_eq!(parsed.tooltip, "&lt;b&gt;");
    }
}
