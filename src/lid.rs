//! Lid-switch / clamshell handling.
//!
//! Switches kanshi output profiles when the laptop lid opens or closes. Lid
//! state comes from logind (`org.freedesktop.login1.Manager`) over D-Bus
//! rather than polling `/proc/acpi`: the `LidClosed` property and
//! `PrepareForSleep` signal are event-driven and fire regardless of logind's
//! suspend policy, which a procfs poll would miss on docked clamshell setups.
//!
//! streamwm additionally holds logind's `handle-lid-switch` inhibitor so an
//! unplug-with-lid-closed does not suspend the machine before profiles can be
//! switched. DRM connector topology (for undock recovery) is still read from
//! `/sys/class/drm`, and kanshi/wlr-randr remain the profile/panel drivers —
//! logind owns lid state, not display profiles.

use std::fs;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use zbus::blocking::{Connection, Proxy};

use crate::config::Lid;

/// Topology check interval while something is going on: for
/// [`SETTLE_TIME`] after an event, while a retry is pending, and always when
/// kernel events are unavailable.
const POLL_INTERVAL: Duration = Duration::from_millis(500);
/// How long to keep checking quickly after an event. Connector state in sysfs
/// can change shortly after the event announcing it, when river reprobes.
const SETTLE_TIME: Duration = Duration::from_secs(5);
/// Topology check interval otherwise, in case an event was missed.
const IDLE_INTERVAL: Duration = Duration::from_secs(30);
/// Delay after the lid opens before switching kanshi. The panel reports
/// "open" before its DRM connector comes back up, so switching immediately
/// makes kanshi apply the profile while the panel is still "disconnected"
/// and leave it disabled.
const OPEN_DEBOUNCE: Duration = Duration::from_millis(1500);
/// Additional wait before a retry switch, to catch the race where kanshi
/// applies the open profile before the panel is ready.
const OPEN_RETRY_DELAY: Duration = Duration::from_millis(2000);
/// Retry interval for a recovery that reported failure (e.g. kanshi has not
/// started yet). Only a failed recovery is retried, so a healthy session does
/// not re-apply its output configuration every tick.
const RECOVERY_RETRY_INTERVAL: Duration = Duration::from_secs(30);
/// Fast retries after an output topology change. Dock removal and resume can
/// race river's DRM reprobe, so a single immediate profile switch is not
/// sufficient even though sysfs already reports the panel as connected.
const UNDOCKED_RETRY_DELAYS: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(5)];

/// Event delivered from the logind and kernel listener threads to the
/// topology/profile thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LidEvent {
    /// Logind reports the lid is now closed (`true`) or open (`false`).
    Closed(bool),
    /// The kernel reports a change to a display connector.
    Topology,
}

const LOGIND_DEST: &str = "org.freedesktop.login1";
const LOGIND_PATH: &str = "/org/freedesktop/login1";
const LOGIND_IFACE: &str = "org.freedesktop.login1.Manager";

/// Spawn the logind lid listener and the topology/profile threads.
pub fn spawn(config: Lid) {
    if !config.enable {
        return;
    }

    let (lid_tx, lid_rx) = mpsc::channel::<LidEvent>();
    let topology_tx = lid_tx.clone();
    let has_uevents = Arc::new(AtomicBool::new(false));
    let has_uevents_thread = has_uevents.clone();
    // Held by the reaction loop: with every listener gone a disconnected
    // channel would return at once and turn its wait into a busy loop.
    let keepalive = lid_tx.clone();

    thread::spawn(move || {
        if let Err(e) = uevent_listener(&topology_tx, &has_uevents_thread) {
            log::warn!("no kernel display events ({e}); polling connectors instead");
        }
        has_uevents_thread.store(false, Ordering::Relaxed);
        // Wake the loop so it notices the change of interval.
        let _ = topology_tx.send(LidEvent::Topology);
    });

    thread::spawn(move || {
        if let Err(e) = logind_listener(lid_tx) {
            log::error!("logind lid listener error: {e}");
        }
    });

    thread::spawn(move || {
        let _keepalive = keepalive;
        run(&config, lid_rx, &has_uevents)
    });
}

/// Forward kernel DRM events (connector hotplug) to `tx` until an error.
/// `active` is set once events are being received.
fn uevent_listener(tx: &mpsc::Sender<LidEvent>, active: &AtomicBool) -> nix::Result<()> {
    use nix::errno::Errno;
    use nix::sys::socket::{
        bind, recv, socket, AddressFamily, MsgFlags, NetlinkAddr, SockFlag, SockProtocol, SockType,
    };
    let fd = socket(
        AddressFamily::Netlink,
        SockType::Datagram,
        SockFlag::SOCK_CLOEXEC,
        SockProtocol::NetlinkKObjectUEvent,
    )?;
    // Multicast group 1 carries the kernel's own events.
    bind(fd.as_raw_fd(), &NetlinkAddr::new(0, 1))?;
    active.store(true, Ordering::Relaxed);

    let mut buf = [0u8; 8192];
    loop {
        let relevant = match recv(fd.as_raw_fd(), &mut buf, MsgFlags::empty()) {
            Ok(n) => is_drm_uevent(&buf[..n]),
            // Events were dropped; one of them may have been ours.
            Err(Errno::ENOBUFS) => true,
            Err(Errno::EINTR) => false,
            Err(e) => return Err(e),
        };
        if relevant && tx.send(LidEvent::Topology).is_err() {
            return Ok(());
        }
    }
}

/// Whether a uevent (NUL-separated `KEY=value` fields) is about DRM.
fn is_drm_uevent(message: &[u8]) -> bool {
    message
        .split(|byte| *byte == 0)
        .any(|field| field == b"SUBSYSTEM=drm")
}

/// How long the reaction loop may wait for an event.
fn wait_time(has_uevents: bool, retry_pending: bool, since_event: Duration) -> Duration {
    if has_uevents && !retry_pending && since_event >= SETTLE_TIME {
        IDLE_INTERVAL
    } else {
        POLL_INTERVAL
    }
}

/// Connect to logind, hold the `handle-lid-switch` inhibitor for the lifetime
/// of the connection, and forward `LidClosed` transitions to `tx`. Blocks
/// until the connection drops (event-driven, no polling).
fn logind_listener(tx: mpsc::Sender<LidEvent>) -> Result<(), Box<dyn std::error::Error>> {
    let conn = Connection::system()?;
    let proxy = Proxy::new(&conn, LOGIND_DEST, LOGIND_PATH, LOGIND_IFACE)?;

    // Hold the handle-lid-switch inhibitor. zbus represents the returned `h`
    // as an OwnedFd; keeping `_inhibitor` alive keeps the lock held. It is
    // released automatically when the connection closes.
    let _inhibitor = inhibit_lid_switch(&proxy);

    // Forward the current lid state as the initial event, then stream
    // subsequent transitions from logind's `LidClosed` property. Unlike the
    // old PrepareForSleep approach, `LidClosed` fires on docked-clamshell
    // transitions as well as plain suspend.
    if let Ok(closed) = proxy.get_property::<bool>("LidClosed") {
        let _ = tx.send(LidEvent::Closed(closed));
    }

    for change in proxy.receive_property_changed::<bool>("LidClosed") {
        if change.name() == "LidClosed" {
            if let Ok(closed) = change.get() {
                if tx.send(LidEvent::Closed(closed)).is_err() {
                    break;
                }
            }
        }
    }
    Ok(())
}

/// Ask logind to take the `handle-lid-switch` inhibitor, returning the fd that
/// must be held open for the inhibition to stay active.
fn inhibit_lid_switch(proxy: &Proxy<'_>) -> Option<zbus::zvariant::OwnedFd> {
    match proxy.call_method(
        "Inhibit",
        &(
            "handle-lid-switch",
            "streamwm",
            "lid profile switching",
            "block",
        ),
    ) {
        Ok(reply) => reply.body().deserialize().ok(),
        Err(e) => {
            log::warn!("could not take logind handle-lid-switch inhibitor: {e}");
            None
        }
    }
}

/// Topology/profile reaction loop. Re-reads DRM topology and lid state on every
/// event, and on a slow interval otherwise.
fn run(config: &Lid, lid_rx: mpsc::Receiver<LidEvent>, has_uevents: &AtomicBool) {
    log::info!("lid listener: using logind lid state and kernel DRM events");

    let mut prev_lid_closed: Option<bool> = None;
    let mut prev_topology: Option<DisplayTopology> = None;
    let mut undocked_retry: Option<(usize, Instant)> = None;
    // Set only while a recovery keeps failing, so a healthy session stops
    // re-applying its output configuration.
    let mut recovery_retry: Option<Instant> = None;
    let mut last_event = Instant::now();
    // The event that ended the last wait.
    let mut woken_by: Option<LidEvent> = None;

    loop {
        let events = woken_by.take().into_iter().chain(lid_rx.try_iter());
        let closed = match latest_lid_event(events) {
            Some(ev) => ev,
            None => prev_lid_closed.unwrap_or(false),
        };

        let topology = display_topology(&config.internal_output);

        let initial_state = prev_topology.is_none();
        let topology_changed = prev_topology != Some(topology);

        // Profile switches are best-effort: a transient failure (kanshi not
        // up yet, D-Bus hiccup) must not kill the listener for the rest of the
        // session: failures only log (inside `run_command`) and the next tick
        // retries.
        if prev_lid_closed.is_none() {
            apply_current_profile(config, closed, topology, "initial display state");
        } else if let Some(prev) = prev_lid_closed {
            if closed != prev {
                if closed {
                    apply_closed_profile(config, topology, "lid closed");
                } else {
                    thread::sleep(OPEN_DEBOUNCE);
                    recover_open_outputs(config, display_topology(&config.internal_output));
                    thread::sleep(OPEN_RETRY_DELAY);
                    recover_open_outputs(config, display_topology(&config.internal_output));
                }
            }
        }

        if !closed && !initial_state {
            let retry_due = undocked_retry.is_some_and(|(_, due)| Instant::now() >= due)
                || recovery_retry.is_some_and(|due| Instant::now() >= due);

            if should_recover_undocked(closed, topology, topology_changed, retry_due) {
                let recovered_at = Instant::now();
                let recovered = recover_undocked(config);
                // A failing recovery (kanshi down, profile missing) is retried
                // until it succeeds; a successful one is not re-applied.
                recovery_retry = (!recovered).then(|| recovered_at + RECOVERY_RETRY_INTERVAL);

                undocked_retry = if topology_changed {
                    Some((0, recovered_at + UNDOCKED_RETRY_DELAYS[0]))
                } else if let Some((retry, _)) = undocked_retry {
                    let next = retry + 1;
                    UNDOCKED_RETRY_DELAYS
                        .get(next)
                        .map(|delay| (next, recovered_at + *delay))
                } else {
                    None
                };
            } else if topology_changed && topology.external_connected {
                undocked_retry = None;
                recovery_retry = None;
                apply_profile(&config.open_profile, "external output connected");
            } else if !topology.internal_connected || topology.external_connected {
                undocked_retry = None;
                recovery_retry = None;
            }
        } else if !initial_state && topology_changed {
            // A dock can be attached or removed while the lid is already
            // closed. Re-evaluate instead of waiting for another lid event.
            apply_closed_profile(config, topology, "closed-lid topology changed");
            undocked_retry = None;
            recovery_retry = None;
        } else {
            undocked_retry = None;
            recovery_retry = None;
        }

        prev_lid_closed = Some(closed);
        prev_topology = Some(topology);

        let retry_pending = undocked_retry.is_some() || recovery_retry.is_some();
        let wait = wait_time(
            has_uevents.load(Ordering::Relaxed),
            retry_pending,
            last_event.elapsed(),
        );
        woken_by = lid_rx.recv_timeout(wait).ok();
        if woken_by.is_some() {
            last_event = Instant::now();
        }
    }
}

/// Consume all pending lid events and return the final `Closed` state.
fn latest_lid_event(events: impl Iterator<Item = LidEvent>) -> Option<bool> {
    let mut closed = None;
    for event in events {
        if let LidEvent::Closed(c) = event {
            closed = Some(c);
        }
    }
    closed
}

/// Apply the profile matching the current lid state and connector topology.
/// Returns whether the profile switch succeeded (used to schedule retries).
fn apply_current_profile(
    config: &Lid,
    closed: bool,
    topology: DisplayTopology,
    reason: &str,
) -> bool {
    if closed {
        apply_closed_profile(config, topology, reason)
    } else if topology.internal_connected && !topology.external_connected {
        recover_undocked(config)
    } else {
        apply_profile(&config.open_profile, reason)
    }
}

/// Apply clamshell only when an external display is available. Keeping the
/// internal panel enabled without one prevents a closed-lid undock from
/// stranding the session on a black screen.
fn apply_closed_profile(config: &Lid, topology: DisplayTopology, reason: &str) -> bool {
    if clamshell_available(topology) {
        apply_profile(&config.close_profile, reason)
    } else {
        log::info!(
            "lid/output recovery: {reason}; no external output is connected, preserving `{}`",
            config.internal_output
        );
        recover_undocked(config)
    }
}

fn clamshell_available(topology: DisplayTopology) -> bool {
    topology.external_connected
}

/// Recover outputs for an open lid based on the current connector topology.
fn recover_open_outputs(config: &Lid, topology: DisplayTopology) -> bool {
    if topology.internal_connected && !topology.external_connected {
        recover_undocked(config)
    } else {
        apply_profile(&config.open_profile, "lid opened")
    }
}

/// Re-enable the internal panel via `wlr-randr` and switch to the undocked
/// kanshi profile. Reports whether both commands succeeded.
fn recover_undocked(config: &Lid) -> bool {
    log::info!(
        "lid/output recovery: internal={} connected, no external outputs; switching kanshi to `{}`",
        config.internal_output,
        config.undocked_profile
    );

    let output_ok = run_command(
        "wlr-randr",
        &["--output", &config.internal_output, "--on", "--preferred"],
    );
    let profile_ok = switch_kanshi_profile(&config.undocked_profile);
    output_ok && profile_ok
}

/// Switch kanshi to a named profile, logging the rationale.
fn apply_profile(profile: &str, reason: &str) -> bool {
    log::info!("lid/output recovery: {reason}; switching kanshi to `{profile}`");
    switch_kanshi_profile(profile)
}

/// Helper predicate determining if undocked panel recovery should trigger.
fn should_recover_undocked(
    closed: bool,
    topology: DisplayTopology,
    topology_changed: bool,
    retry_due: bool,
) -> bool {
    !closed
        && topology.internal_connected
        && !topology.external_connected
        && (topology_changed || retry_due)
}

/// Split comma-separated fallback profile list into individual profile candidate names.
fn profile_candidates(profile: &str) -> Vec<&str> {
    profile
        .split(',')
        .map(str::trim)
        .filter(|candidate| !candidate.is_empty())
        .collect()
}

/// Execute `kanshictl switch <profile>` trying each profile candidate until one succeeds.
fn switch_kanshi_profile(profile: &str) -> bool {
    let profiles = profile_candidates(profile);
    if profiles.is_empty() {
        log::warn!("no kanshi profile configured for output recovery");
        return false;
    }

    for profile in profiles {
        if run_command("kanshictl", &["switch", profile]) {
            return true;
        }
    }

    log::warn!("none of the configured kanshi profiles matched: `{profile}`");
    false
}

/// Execute an external CLI command synchronously and return true if exit status was success.
fn run_command(program: &str, args: &[&str]) -> bool {
    match Command::new(program).args(args).output() {
        Ok(output) if output.status.success() => true,
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            log::warn!(
                "output recovery command `{program} {}` failed with {}: {}",
                args.join(" "),
                output.status,
                stderr.trim()
            );
            false
        }
        Err(error) => {
            log::warn!(
                "could not run output recovery command `{program} {}`: {error}",
                args.join(" ")
            );
            false
        }
    }
}

/// State representation of connected display outputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DisplayTopology {
    /// True if internal laptop panel DRM connector is connected.
    internal_connected: bool,
    /// True if at least one external monitor DRM connector is connected.
    external_connected: bool,
}

/// Read DRM connector state from `/sys/class/drm`.
fn display_topology(internal_output: &str) -> DisplayTopology {
    let mut topology = DisplayTopology {
        internal_connected: false,
        external_connected: false,
    };

    let Ok(entries) = fs::read_dir("/sys/class/drm") else {
        return topology;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(output_name) = drm_output_name(name) else {
            continue;
        };

        if connector_is_connected(&path) {
            if output_name == internal_output {
                topology.internal_connected = true;
            } else {
                topology.external_connected = true;
            }
        }
    }

    topology
}

fn connector_is_connected(path: &Path) -> bool {
    fs::read_to_string(path.join("status"))
        .map(|status| status.trim() == "connected")
        .unwrap_or(false)
}

fn drm_output_name(card_name: &str) -> Option<&str> {
    let (_, output) = card_name.split_once('-')?;
    Some(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_output_name_from_drm_connector() {
        assert_eq!(drm_output_name("card1-eDP-1"), Some("eDP-1"));
        assert_eq!(drm_output_name("card1-DP-2"), Some("DP-2"));
        assert_eq!(drm_output_name("renderD128"), None);
    }

    #[test]
    fn parses_kanshi_profile_fallbacks() {
        assert_eq!(
            profile_candidates("office, home ,,"),
            vec!["office", "home"]
        );
    }

    #[test]
    fn recovery_requires_an_open_lid_and_only_the_internal_output() {
        let undocked = DisplayTopology {
            internal_connected: true,
            external_connected: false,
        };
        let docked = DisplayTopology {
            internal_connected: true,
            external_connected: true,
        };

        assert!(should_recover_undocked(false, undocked, true, false));
        assert!(should_recover_undocked(false, undocked, false, true));
        assert!(!should_recover_undocked(true, undocked, true, true));
        assert!(!should_recover_undocked(false, docked, true, true));
    }

    #[test]
    fn clamshell_requires_an_external_output() {
        let external = DisplayTopology {
            internal_connected: true,
            external_connected: true,
        };
        let internal_only = DisplayTopology {
            internal_connected: true,
            external_connected: false,
        };

        assert!(clamshell_available(external));
        assert!(!clamshell_available(internal_only));
    }

    #[test]
    fn only_drm_uevents_are_relevant() {
        assert!(is_drm_uevent(
            b"change@/devices/x/drm/card1\0ACTION=change\0SUBSYSTEM=drm\0HOTPLUG=1\0"
        ));
        assert!(!is_drm_uevent(b"add@/x\0SUBSYSTEM=drm_dp_aux_dev\0"));
        assert!(!is_drm_uevent(b""));
    }

    #[test]
    fn waits_long_only_when_idle_and_events_work() {
        let idle = SETTLE_TIME;
        assert_eq!(wait_time(true, false, idle), IDLE_INTERVAL);
        assert_eq!(wait_time(false, false, idle), POLL_INTERVAL);
        assert_eq!(wait_time(true, true, idle), POLL_INTERVAL);
        assert_eq!(wait_time(true, false, Duration::ZERO), POLL_INTERVAL);
    }

    #[test]
    fn latest_lid_event_returns_last_closed_state() {
        let (tx, rx) = mpsc::channel();
        tx.send(LidEvent::Closed(true)).unwrap();
        tx.send(LidEvent::Closed(false)).unwrap();
        tx.send(LidEvent::Topology).unwrap();
        assert_eq!(latest_lid_event(rx.try_iter()), Some(false));
    }
}
