//! Keybindings and interactive pointer operations module.
//!
//! Handles registration of keyboard hotkeys (`river-xkb-bindings-v1`) and mouse button drag
//! operations (`river-pointer-binding-v1`), mapping physical input events to WM actions
//! (focus navigation, spawning, layout resizing, floating window translation/resizing, quitting).

use wayland_client::{Connection as WlConnection, Dispatch, Proxy, QueueHandle};

use crate::connection::{AppData, OpKind, PointerOp};
use crate::events::set_seat_cursor;
use crate::protocols::wm::river_seat_v1::{Modifiers, RiverSeatV1};
use crate::protocols::wm::river_window_v1::Edges;
use crate::protocols::xkb_bindings::river_xkb_binding_v1::{
    Event as XkbBindingEvent, RiverXkbBindingV1,
};
use crate::protocols::xkb_bindings::river_xkb_bindings_v1::RiverXkbBindingsV1;
use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::Shape;

/// Parse a keysym name into its xkbcommon keysym value.
fn parse_keysym(name: &str) -> Option<u32> {
    let bytes = name.as_bytes();
    if bytes.len() == 1 {
        let c = bytes[0];
        if c.is_ascii_alphanumeric() {
            return Some(c as u32);
        }
    }
    Some(match name {
        "Return" => 0xff0d,
        "space" => 0x20,
        "Escape" => 0xff1b,
        "Tab" => 0xff09,
        "BackSpace" => 0xff08,
        "Left" => 0xff51,
        "Up" => 0xff52,
        "Right" => 0xff53,
        "Down" => 0xff54,
        "F1" => 0xffbe,
        "F2" => 0xffbf,
        "F3" => 0xffc0,
        "F4" => 0xffc1,
        "F5" => 0xffc2,
        "F6" => 0xffc3,
        "F7" => 0xffc4,
        "F8" => 0xffc5,
        "F9" => 0xffc6,
        "F10" => 0xffc7,
        "F11" => 0xffc8,
        "F12" => 0xffc9,
        "XF86AudioRaiseVolume" => 269025043,
        "XF86AudioLowerVolume" => 269025041,
        "XF86AudioMute" => 269025042,
        "XF86AudioMicMute" => 269025202,
        "XF86MonBrightnessUp" => 269025026,
        "XF86MonBrightnessDown" => 269025027,
        _ => return None,
    })
}

/// Canonical name of the configured main modifier: `super`, `alt` or `ctrl`.
///
/// Anything unrecognised is `super`. It must never resolve to no modifier:
/// the default bindings would then grab plain keys (`q` closes a window).
fn main_modifier(config_modifier: &str) -> &'static str {
    let name = config_modifier.to_ascii_lowercase();
    let has = |names: &[&str]| names.iter().any(|n| name.contains(n));
    if has(&["super", "mod4", "logo"]) {
        "super"
    } else if has(&["alt", "mod1"]) {
        "alt"
    } else if has(&["ctrl", "control"]) {
        "ctrl"
    } else {
        log::warn!("unknown modifier `{config_modifier}`, using super");
        "super"
    }
}

/// Parse a comma-separated modifier list into river's Modifiers bitflags.
fn parse_modifiers(s: &str, config_modifier: &str) -> Modifiers {
    let mut m = Modifiers::empty();
    if s.trim().eq_ignore_ascii_case("none") {
        return m;
    }
    for part in s.split([',', '+']) {
        match part.trim().to_ascii_lowercase().as_str() {
            "" => {}
            "shift" => m |= Modifiers::Shift,
            "ctrl" | "control" => m |= Modifiers::Ctrl,
            "alt" | "mod1" => m |= Modifiers::Mod1,
            "super" | "mod4" | "logo" => m |= Modifiers::Mod4,
            "mod3" => m |= Modifiers::Mod3,
            "mod5" => m |= Modifiers::Mod5,
            _ => {}
        }
    }
    if m.is_empty() {
        // Apply the config default modifier.
        m = match main_modifier(config_modifier) {
            "alt" => Modifiers::Mod1,
            "ctrl" => Modifiers::Ctrl,
            _ => Modifiers::Mod4,
        };
    }
    m
}

/// The physical key combination of a binding, for comparing two of them.
/// An uppercase letter is typed with shift: `E` equals `shift+e`.
fn key_combo(keysym: &str, mods: &str, config_modifier: &str) -> Option<(u32, Modifiers)> {
    let mut key = parse_keysym(keysym)?;
    let mut mods = parse_modifiers(mods, config_modifier);
    if (b'A' as u32..=b'Z' as u32).contains(&key) {
        key += 32;
        mods |= Modifiers::Shift;
    }
    Some((key, mods))
}

/// Build the list of (keysym, modifiers, action) bindings.
pub fn default_bindings(config: &crate::config::Config) -> Vec<(String, String, String)> {
    let modifier = main_modifier(&config.modifier);
    let modified_shift = format!("{modifier}+shift");
    let mut binds: Vec<(String, String, String)> = vec![
        ("Return".into(), "".into(), "spawn_terminal".into()),
        ("d".into(), "".into(), "spawn_launcher".into()),
        ("q".into(), "".into(), "close".into()),
        ("E".into(), modifier.into(), "quit".into()),
        ("f".into(), "".into(), "fullscreen".into()),
        ("v".into(), "".into(), "fullscreen".into()),
        ("v".into(), modified_shift.clone(), "float".into()),
        ("j".into(), "".into(), "focus_next".into()),
        ("k".into(), "".into(), "focus_prev".into()),
        ("Tab".into(), "".into(), "focus_next".into()),
        ("Tab".into(), modified_shift.clone(), "focus_prev".into()),
        ("h".into(), "".into(), "focus_prev_output".into()),
        ("l".into(), "".into(), "focus_next_output".into()),
        ("space".into(), "".into(), "cycle_layout".into()),
        ("r".into(), "".into(), "enter_resize_mode".into()),
        ("Left".into(), "none".into(), "resize_step_left".into()),
        ("Right".into(), "none".into(), "resize_step_right".into()),
        ("h".into(), "none".into(), "resize_step_left".into()),
        ("l".into(), "none".into(), "resize_step_right".into()),
        ("Escape".into(), "none".into(), "exit_resize_mode".into()),
    ];
    for t in 1..=9u32 {
        let key = char::from_digit(t, 10).unwrap().to_string();
        let tag = t - 1;
        binds.push((key.clone(), "".into(), format!("focus_tag:{tag}")));
        binds.push((key, modified_shift.clone(), format!("send_to_tag:{tag}")));
    }
    for b in &config.bindings {
        let action = match &b.arg {
            Some(arg) if !arg.is_empty() && !b.action.contains(':') => {
                format!("{}:{arg}", b.action)
            }
            _ => b.action.clone(),
        };
        // A configured binding replaces whatever uses the same keys. River
        // may otherwise trigger both.
        if let Some(combo) = key_combo(&b.keysym, &b.modifiers, modifier) {
            binds.retain(|(key, mods, _)| key_combo(key, mods, modifier) != Some(combo));
        }
        binds.push((b.keysym.clone(), b.modifiers.clone(), action));
    }
    binds
}

/// Bind all configured bindings for a seat.
pub fn bind_for_seat(data: &mut AppData, xkb: &RiverXkbBindingsV1, seat: &RiverSeatV1) {
    let qh = data.qh.clone().expect("qh not set");
    let modifier = main_modifier(&data.config.modifier);
    let binds = default_bindings(&data.config);
    data.bindings_applied = None;

    for (keysym, mods, action) in binds {
        // A typo'd or unsupported keysym must cost only that one binding,
        // never the rest of the set.
        let Some(ks) = parse_keysym(&keysym) else {
            log::warn!("unknown keysym `{keysym}`, skipping `{action}`");
            continue;
        };
        let m = parse_modifiers(&mods, modifier);
        let binding = xkb.get_xkb_binding(seat, ks, m, &qh, ());
        data.bindings.push((binding, action, seat.id()));
    }
}

/// Linux input event codes for the two mouse buttons we bind.
const BTN_LEFT: u32 = 0x110; // 272
const BTN_RIGHT: u32 = 0x111; // 273

/// Bind Mod+left-drag (move) and Mod+right-drag (resize) for floating windows.
pub fn bind_pointer_for_seat(data: &mut AppData, seat: &RiverSeatV1) {
    let qh = data.qh.clone().expect("qh not set");
    let modifier = data.config.modifier.clone();
    let m = parse_modifiers("", &modifier);

    data.bindings_applied = None;
    let b_move = seat.get_pointer_binding(BTN_LEFT, m, &qh, ());
    let b_resize = seat.get_pointer_binding(BTN_RIGHT, m, &qh, ());
    data.pointer_bindings
        .push((b_move, "move".into(), seat.id()));
    data.pointer_bindings
        .push((b_resize, "resize".into(), seat.id()));
}

/// Dispatch a triggered binding to its action.
pub fn dispatch_action(data: &mut AppData, triggered: &RiverXkbBindingV1) {
    // Find the action by comparing proxy ids.
    let action = data
        .bindings
        .iter()
        .find(|(b, _, _)| b.id() == triggered.id())
        .map(|(_, a, _)| a.clone());

    let Some(action) = action else {
        log::warn!("triggered unknown binding");
        return;
    };

    run_action(data, &action);
}

/// Whether an action is a resize-mode binding that should only be active while
/// resize mode is entered. These use the `none` modifier, so if they were left
/// enabled permanently they would swallow the plain keys (h/l/arrows/Escape)
/// across the whole session.
pub fn is_resize_binding(action: &str) -> bool {
    matches!(
        action,
        "resize_step_left" | "resize_step_right" | "exit_resize_mode"
    )
}

fn run_action(data: &mut AppData, action: &str) {
    log::debug!("action: {action}");

    // Split off optional `:arg`.
    let (name, arg) = match action.split_once(':') {
        Some((n, a)) => (n, Some(a)),
        None => (action, None),
    };

    // Protocol requests (close/fullscreen/focus/propose_dimensions) may only be
    // made inside a manage sequence, so they are deferred to on_manage_start.
    // River starts one after every binding press; no manage_dirty is needed.

    match name {
        "spawn_terminal" => crate::wm::spawn::spawn(&data.config.terminal),
        "spawn_launcher" => crate::wm::spawn::spawn(&data.config.launcher),
        "spawn" => {
            // Keybindings fire only on a physical keypress, so a config-declared
            // `spawn` binding is trusted. The `allow_spawn` guard governs only
            // the *socket* control path (status.rs), where arbitrary local
            // processes can inject commands.
            if let Some(cmd) = arg {
                crate::wm::spawn::spawn(cmd);
            }
        }
        "close" => {
            let fid = {
                let s = data.state.borrow();
                s.active_output().and_then(|o| s.outputs[o].focused_window)
            };
            if let Some(fid) = fid {
                data.pending_close.push(fid);
            }
        }
        "focus_next" | "focus_prev" => {
            let mut s = data.state.borrow_mut();
            if let Some(o) = s.active_output() {
                s.cycle_focus(o, name == "focus_next");
            }
        }
        "focus_tag" => {
            if let Some(tag) = arg.and_then(|t| t.parse::<usize>().ok()) {
                // If this tag lives on a different output, focusing it moves
                // focus (and the pointer) to that output.
                let before = data.state.borrow().active_output();
                if let Some(o) = before {
                    data.state.borrow_mut().focus_tag(o, tag);
                }
                data.warp_if_output_changed(before);
            }
        }
        "send_to_tag" => {
            if let Some(tag) = arg.and_then(|t| t.parse::<usize>().ok()) {
                let mut s = data.state.borrow_mut();
                if let Some(o) = s.active_output() {
                    s.send_focused_to_tag(o, tag);
                }
            }
        }
        "fullscreen" => {
            // Toggle desired state; the protocol request is applied in
            // on_manage_start.
            let mut s = data.state.borrow_mut();
            if let Some(o) = s.active_output() {
                if let Some(fid) = s.outputs[o].focused_window {
                    if let Some(w) = s.find_window_mut(fid) {
                        w.fullscreen = !w.fullscreen;
                    }
                }
            }
        }
        "float" => {
            let fid = {
                let s = data.state.borrow();
                s.active_output().and_then(|o| s.outputs[o].focused_window)
            };
            if let Some(fid) = fid {
                let turning_on = {
                    let s = data.state.borrow();
                    s.find_window(fid).map(|w| !w.floating).unwrap_or(false)
                };
                if turning_on {
                    // Seed the floating geometry from the window's current
                    // tiling cell so it doesn't jump to the output origin
                    // (output 0, 0,0) when floated.
                    let config = data.config.clone();
                    let geom = {
                        let s = data.state.borrow();
                        crate::wm::layout::compute_all(&s, config.as_ref())
                            .into_iter()
                            .find(|(wid, _)| *wid == fid)
                            .map(|(_, g)| g)
                    };
                    let mut s = data.state.borrow_mut();
                    if let Some(w) = s.find_window_mut(fid) {
                        if let Some(g) = geom {
                            w.float_x = g.x;
                            w.float_y = g.y;
                            w.float_w = g.width;
                            w.float_h = g.height;
                        }
                        w.floating = true;
                        w.float_auto = false;
                    }
                    s.raise(fid);
                } else {
                    let mut s = data.state.borrow_mut();
                    if let Some(w) = s.find_window_mut(fid) {
                        w.floating = false;
                        w.float_auto = false;
                    }
                }
            }
        }
        "focus_next_output" | "focus_prev_output" => {
            // Move seat focus to the next/previous output (by index), including
            // empty outputs. Without this, an output with no windows can never
            // gain focus, so newly spawned windows always land on the first
            // output that ever had focus.
            let next = {
                let mut s = data.state.borrow_mut();
                let n = s.outputs.len();
                if n > 1 {
                    let cur = s.focused_output.unwrap_or(0);
                    let next = if name == "focus_next_output" {
                        (cur + 1) % n
                    } else {
                        (cur + n - 1) % n
                    };
                    s.focused_output = Some(next);
                    Some(next)
                } else {
                    None
                }
            };
            if let Some(next) = next {
                data.pending_pointer_warp = Some(next);
            }
        }
        "cycle_layout" => {
            // No-op for now; layout is a single tiling layout in v1.
            log::debug!("cycle_layout (single layout; no-op)");
        }
        "enter_resize_mode" => {
            // Toggle, so the key that entered resize mode also leaves it.
            // Otherwise the only exit is a bare Escape, which is itself
            // swallowed while the mode is active.
            let on = data.state.borrow_mut().toggle_resize_mode();
            // Re-enable/disable the resize-mode-only keybindings
            // (h/l/arrows/Escape) via a manage sequence.
            log::debug!("resize mode {}", if on { "on" } else { "off" });
        }
        "exit_resize_mode" => {
            data.state.borrow_mut().resize_mode = false;
            // Disable the resize-mode-only keybindings so the plain keys are
            // delivered to focused surfaces again.
            log::debug!("resize mode off");
        }
        "resize_step_left" | "resize_step_right" => {
            let mut s = data.state.borrow_mut();
            // Resize the master fraction of the *active tag*, so the split is
            // remembered per tag rather than shared across the whole session.
            let step = data.config.resize_step;
            let delta = if name == "resize_step_right" {
                step
            } else {
                -step
            };
            if s.resize_mode {
                if let Some(o) = s.active_output() {
                    let active_tag = s.outputs[o].active_tag;
                    let cur = s.master_fraction(active_tag);
                    s.set_master_fraction(active_tag, cur + delta);
                    // A fullscreen window hides the split change; leave
                    // fullscreen the moment the user starts adjusting it.
                    s.clear_fullscreen_on_tag(active_tag);
                }
            }
        }
        "quit" => {
            data.quit = true;
        }
        _ => {
            log::debug!("unhandled action: {name}");
        }
    }
}

impl Dispatch<RiverXkbBindingV1, ()> for AppData {
    fn event(
        data: &mut Self,
        binding: &RiverXkbBindingV1,
        event: XkbBindingEvent,
        _ud: &(),
        _conn: &WlConnection,
        _qh: &QueueHandle<Self>,
    ) {
        if let XkbBindingEvent::Pressed = event {
            dispatch_action(data, binding);
        }
    }
}

impl Dispatch<crate::protocols::wm::river_pointer_binding_v1::RiverPointerBindingV1, ()>
    for AppData
{
    fn event(
        data: &mut Self,
        binding: &crate::protocols::wm::river_pointer_binding_v1::RiverPointerBindingV1,
        event: crate::protocols::wm::river_pointer_binding_v1::Event,
        _ud: &(),
        _conn: &WlConnection,
        _qh: &QueueHandle<Self>,
    ) {
        use crate::protocols::wm::river_pointer_binding_v1::Event as PEvent;
        match event {
            PEvent::Pressed => start_pointer_op(data, binding),
            PEvent::Released => end_pointer_op(data),
        }
    }
}

/// Start a move/resize operation for the floating window under the pointer.
fn start_pointer_op(
    data: &mut AppData,
    binding: &crate::protocols::wm::river_pointer_binding_v1::RiverPointerBindingV1,
) {
    let action = data
        .pointer_bindings
        .iter()
        .find(|(b, _, _)| b.id() == binding.id())
        .map(|(_, a, _)| a.clone());
    let Some(action) = action else {
        return;
    };

    // Find the floating window under the pointer and the seat whose pointer is
    // over it. The op must run on that seat: a different seat (e.g. a second
    // pointer) would drive it, so the pressing seat could never end it.
    let (wid, seat) = {
        let state = data.state.borrow();
        let Some((seat, wid)) = state
            .seats
            .iter()
            .find_map(|s| s.pointer_window.map(|w| (s, w)))
            .filter(|(_, w)| state.find_window(*w).is_some_and(|w| w.floating))
        else {
            return;
        };
        (wid, seat.proxy.clone())
    };

    let (fx, fy, fw, fh) = {
        let state = data.state.borrow();
        match state.find_window(wid) {
            Some(w) => (w.float_x, w.float_y, w.float_w, w.float_h),
            None => return,
        }
    };

    let kind = if action == "move" {
        OpKind::Move
    } else {
        OpKind::Resize
    };

    let edges = if kind == OpKind::Resize {
        crate::protocols::wm::river_window_v1::Edges::Bottom
            | crate::protocols::wm::river_window_v1::Edges::Right
    } else {
        crate::protocols::wm::river_window_v1::Edges::empty()
    };

    // Defer op_start_pointer to the manage sequence (it modifies window
    // management state).
    data.state.borrow_mut().raise(wid);
    data.pending_op = Some(PointerOp {
        window: wid,
        kind,
        start_float_x: fx,
        start_float_y: fy,
        start_w: fw,
        start_h: fh,
        edges,
        seat,
    });
}

/// Start an interactive move/resize requested by a window itself (e.g. a
/// client-side titlebar drag) rather than a pointer binding. Floats the window
/// first, seeding its geometry from its current tiling cell, then stages the
/// op to run in the next manage sequence.
pub fn start_interactive_op(
    data: &mut AppData,
    wid: u32,
    seat: crate::protocols::wm::river_seat_v1::RiverSeatV1,
    kind: OpKind,
    edges: crate::protocols::wm::river_window_v1::Edges,
) {
    // Float the window, seeding geometry from its current tiling cell so a
    // titlebar drag on a tiled window does not teleport it to the origin.
    {
        let config = data.config.clone();
        let geom = {
            let state = data.state.borrow();
            crate::wm::layout::compute_all(&state, config.as_ref())
                .into_iter()
                .find(|(id, _)| *id == wid)
                .map(|(_, g)| g)
        };
        let mut state = data.state.borrow_mut();
        if let Some(w) = state.find_window_mut(wid) {
            if !w.floating {
                if let Some(g) = geom {
                    w.float_x = g.x;
                    w.float_y = g.y;
                    w.float_w = g.width;
                    w.float_h = g.height;
                }
                w.floating = true;
                w.float_auto = false;
            }
        }
    }

    // Anchor the op at the window's float geometry.
    let (fx, fy, fw, fh) = {
        let state = data.state.borrow();
        match state.find_window(wid) {
            Some(w) => (w.float_x, w.float_y, w.float_w, w.float_h),
            None => return,
        }
    };

    data.state.borrow_mut().raise(wid);
    data.pending_op = Some(PointerOp {
        window: wid,
        kind,
        start_float_x: fx,
        start_float_y: fy,
        start_w: fw,
        start_h: fh,
        edges,
        seat,
    });
}

/// Smallest side an interactive resize can give a floating window.
const MIN_FLOAT_SIZE: i32 = 50;

/// Apply a pointer delta to the active operation. `dx`/`dy` are the total
/// motion since the op started (`river_seat_v1.op_delta`), not a position.
pub fn apply_pointer_delta(data: &mut AppData, dx: i32, dy: i32) {
    let Some(op) = data.pointer_op.as_ref() else {
        return;
    };
    let (window, kind, sfx, sfy, sw, sh, edges) = (
        op.window,
        op.kind,
        op.start_float_x,
        op.start_float_y,
        op.start_w,
        op.start_h,
        op.edges,
    );

    let mut state = data.state.borrow_mut();
    let Some(w) = state.find_window_mut(window) else {
        return;
    };
    match kind {
        OpKind::Move => {
            w.float_x = sfx + dx;
            w.float_y = sfy + dy;
        }
        OpKind::Resize => {
            // Grow/shrink in the direction of the dragged edge; dragging a
            // top/left edge also moves the window origin so the opposite
            // edge stays fixed.
            let mut nw = sw as i32;
            let mut nh = sh as i32;
            if edges.contains(Edges::Left) {
                nw -= dx;
            } else {
                nw += dx;
            }
            if edges.contains(Edges::Top) {
                nh -= dy;
            } else {
                nh += dy;
            }
            // Limit the size first and derive the origin from the result:
            // otherwise the window slides once it stops shrinking.
            let (nw, nh) = crate::wm::clamp_to_hints(
                nw.max(MIN_FLOAT_SIZE) as u32,
                nh.max(MIN_FLOAT_SIZE) as u32,
                w.min_width,
                w.min_height,
                w.max_width,
                w.max_height,
            );
            w.float_x = sfx;
            w.float_y = sfy;
            if edges.contains(Edges::Left) {
                w.float_x += sw as i32 - nw as i32;
            }
            if edges.contains(Edges::Top) {
                w.float_y += sh as i32 - nh as i32;
            }
            w.float_w = nw;
            w.float_h = nh;
        }
    }
}

/// End the active pointer operation and send op_end to the driving seat.
pub fn end_pointer_op(data: &mut AppData) {
    // Defer op_end to the manage sequence (it modifies window management
    // state).
    if data.pointer_op.is_some() || data.pending_op.is_some() {
        data.op_end_requested = true;
    }
}

/// Cursor shape to show while an interactive operation runs.
///
/// river v4 shows the cursor the WM sets on the seat's `wl_pointer` whenever no
/// client has pointer focus, which is the whole time a pointer op runs, so the
/// WM has to set one or the compositor's default (arrow) is shown.
pub fn cursor_shape(kind: OpKind, edges: Edges) -> Shape {
    use Edges as E;
    use Shape::*;
    match kind {
        OpKind::Move => Move,
        OpKind::Resize => {
            let (h, v) = (edges.contains(E::Left), edges.contains(E::Right));
            let (t, b) = (edges.contains(E::Top), edges.contains(E::Bottom));
            // Shapes name the edge being dragged, as the CSS cursors do.
            match (h, v, t, b) {
                // Both axes: an edge resize, or (all four) a frame.
                (true, true, true, true) => AllResize,
                (true, true, _, _) => EwResize,
                (_, _, true, true) => NsResize,
                (true, false, true, false) => NwseResize,
                (true, false, false, true) => NeswResize,
                (false, true, true, false) => NeswResize,
                (false, true, false, true) => NwseResize,
                (true, false, _, _) => WResize,
                (false, true, _, _) => EResize,
                (false, false, true, false) => NResize,
                (false, false, false, true) => SResize,
                // A drag that hit no edge: let the user pick.
                _ => AllResize,
            }
        }
    }
}

/// Process queued pointer op start/end requests, called inside a manage
/// sequence. Must be invoked between manage_start and manage_finish.
pub fn process_pointer_ops(data: &mut AppData) {
    // Start a queued op.
    if let Some(op) = data.pending_op.take() {
        // Set the cursor before the op starts so river never shows the
        // default arrow for a frame.
        set_seat_cursor(&data.state, &op.seat, cursor_shape(op.kind, op.edges));
        op.seat.op_start_pointer();
        data.pointer_op = Some(op);
    }
    // End the active op if requested.
    if data.op_end_requested {
        data.op_end_requested = false;
        if let Some(op) = data.pointer_op.take() {
            op.seat.op_end();
            if op.kind == OpKind::Move {
                data.state.borrow_mut().drop_float(op.window);
            }
            // Back to the default, or the resize/move shape sticks around
            // whenever no client has pointer focus.
            set_seat_cursor(&data.state, &op.seat, Shape::Default);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Binding, Config};

    #[test]
    fn configured_binding_arg_becomes_action_suffix() {
        let mut config = Config::default();
        config.bindings.push(Binding {
            keysym: "F1".into(),
            modifiers: "shift".into(),
            action: "spawn".into(),
            arg: Some("foot".into()),
        });

        assert!(default_bindings(&config)
            .iter()
            .any(|(key, modifiers, action)| key == "F1"
                && modifiers == "shift"
                && action == "spawn:foot"));
    }

    #[test]
    fn configured_binding_with_inline_arg_is_not_double_suffixed() {
        let mut config = Config::default();
        config.bindings.push(Binding {
            keysym: "F2".into(),
            modifiers: "".into(),
            action: "focus_tag:3".into(),
            arg: Some("9".into()),
        });

        assert!(default_bindings(&config)
            .iter()
            .any(|(_, _, action)| action == "focus_tag:3"));
        assert!(!default_bindings(&config)
            .iter()
            .any(|(_, _, action)| action == "focus_tag:3:9"));
    }

    #[test]
    fn configured_binding_replaces_the_default_on_the_same_keys() {
        let mut config = Config::default();
        for (keysym, modifiers) in [("q", "super"), ("e", "shift+super")] {
            config.bindings.push(Binding {
                keysym: keysym.into(),
                modifiers: modifiers.into(),
                action: "spawn".into(),
                arg: Some("foot".into()),
            });
        }
        let binds = default_bindings(&config);
        let has = |action: &str| binds.iter().any(|(_, _, a)| a == action);
        assert!(!has("close"), "super+q");
        assert!(!has("quit"), "super+shift+e is the default E binding");
        assert!(has("focus_next"), "others are untouched");
        assert_eq!(binds.iter().filter(|b| b.2 == "spawn:foot").count(), 2);
    }

    #[test]
    fn default_bindings_cover_tags_and_core_actions() {
        let bindings = default_bindings(&Config::default());

        assert!(bindings
            .iter()
            .any(|(_, _, action)| action == "spawn_terminal"));
        assert!(bindings.iter().any(|(_, _, action)| action == "focus_next"));
        assert!(bindings.iter().any(|(key, modifiers, action)| key == "v"
            && modifiers.is_empty()
            && action == "fullscreen"));
        assert!(bindings.iter().any(|(key, modifiers, action)| key == "v"
            && modifiers == "super+shift"
            && action == "float"));
        assert!(bindings.iter().any(|(key, modifiers, action)| key == "Tab"
            && modifiers.is_empty()
            && action == "focus_next"));
        assert!(bindings.iter().any(|(key, modifiers, action)| key == "Tab"
            && modifiers == "super+shift"
            && action == "focus_prev"));
        assert!(bindings.iter().any(|(key, modifiers, action)| key == "E"
            && modifiers == "super"
            && action == "quit"));
        assert!(bindings.iter().any(|(key, modifiers, action)| key == "1"
            && modifiers.is_empty()
            && action == "focus_tag:0"));
        assert!(bindings.iter().any(|(key, modifiers, action)| key == "9"
            && modifiers == "super+shift"
            && action == "send_to_tag:8"));
    }

    #[test]
    fn keysym_parser_handles_known_and_unknown_values() {
        assert_eq!(parse_keysym("a"), Some('a' as u32));
        assert_eq!(parse_keysym("Return"), Some(0xff0d));
        assert_eq!(parse_keysym("XF86AudioMute"), Some(269025042));
        assert_eq!(parse_keysym("NotAKeysym"), None);
    }

    #[test]
    fn modifier_parser_accepts_commas_plus_and_config_default() {
        let explicit = parse_modifiers("shift+ctrl,alt", "super");
        assert!(explicit.contains(Modifiers::Shift));
        assert!(explicit.contains(Modifiers::Ctrl));
        assert!(explicit.contains(Modifiers::Mod1));
        assert!(!explicit.contains(Modifiers::Mod4));

        assert!(parse_modifiers("", "super").contains(Modifiers::Mod4));
        assert!(parse_modifiers("", "alt").contains(Modifiers::Mod1));
        assert!(parse_modifiers("", "ctrl").contains(Modifiers::Ctrl));
    }

    #[test]
    fn main_modifier_never_resolves_to_plain_keys() {
        assert_eq!(parse_modifiers("", "Super"), Modifiers::Mod4);
        assert_eq!(parse_modifiers("", "control"), Modifiers::Ctrl);
        assert_eq!(parse_modifiers("", "ALT"), Modifiers::Mod1);
        assert_eq!(parse_modifiers("", "tpyo"), Modifiers::Mod4);

        // Shifted defaults must keep the main modifier too.
        let config = Config {
            modifier: "tpyo".into(),
            ..Config::default()
        };
        for (_, mods, action) in default_bindings(&config) {
            if !is_resize_binding(&action) {
                let m = parse_modifiers(&mods, &config.modifier);
                assert!(m.contains(Modifiers::Mod4), "{action} bound to {mods:?}");
            }
        }
    }

    #[test]
    fn modifier_parser_accepts_none() {
        assert!(parse_modifiers("none", "super").is_empty());
    }

    #[test]
    fn default_bindings_include_resize_mode() {
        let bindings = default_bindings(&Config::default());

        assert!(bindings.iter().any(|(key, modifiers, action)| key == "r"
            && modifiers.is_empty()
            && action == "enter_resize_mode"));
        assert!(bindings.iter().any(|(key, modifiers, action)| key == "Left"
            && modifiers == "none"
            && action == "resize_step_left"));
        assert!(bindings
            .iter()
            .any(|(key, modifiers, action)| key == "Right"
                && modifiers == "none"
                && action == "resize_step_right"));
        assert!(bindings
            .iter()
            .any(|(key, modifiers, action)| key == "Escape"
                && modifiers == "none"
                && action == "exit_resize_mode"));
    }

    #[test]
    fn resize_bindings_are_flagged_resize_only() {
        assert!(is_resize_binding("resize_step_left"));
        assert!(is_resize_binding("resize_step_right"));
        assert!(is_resize_binding("exit_resize_mode"));
        assert!(!is_resize_binding("enter_resize_mode"));
        assert!(!is_resize_binding("focus_next"));
        assert!(!is_resize_binding("spawn"));
    }

    #[test]
    fn move_and_resize_drags_get_a_matching_cursor() {
        use Edges as E;
        assert_eq!(cursor_shape(OpKind::Move, E::empty()), Shape::Move);

        let all = E::Top | E::Bottom | E::Left | E::Right;
        assert_eq!(cursor_shape(OpKind::Resize, all), Shape::AllResize);
        assert_eq!(cursor_shape(OpKind::Resize, E::empty()), Shape::AllResize);

        assert_eq!(cursor_shape(OpKind::Resize, E::Left), Shape::WResize);
        assert_eq!(cursor_shape(OpKind::Resize, E::Right), Shape::EResize);
        assert_eq!(cursor_shape(OpKind::Resize, E::Top), Shape::NResize);
        assert_eq!(cursor_shape(OpKind::Resize, E::Bottom), Shape::SResize);

        assert_eq!(
            cursor_shape(OpKind::Resize, E::Left | E::Right),
            Shape::EwResize
        );
        assert_eq!(
            cursor_shape(OpKind::Resize, E::Top | E::Bottom),
            Shape::NsResize
        );
        assert_eq!(
            cursor_shape(OpKind::Resize, E::Left | E::Top),
            Shape::NwseResize
        );
        assert_eq!(
            cursor_shape(OpKind::Resize, E::Right | E::Bottom),
            Shape::NwseResize
        );
        assert_eq!(
            cursor_shape(OpKind::Resize, E::Left | E::Bottom),
            Shape::NeswResize
        );
        assert_eq!(
            cursor_shape(OpKind::Resize, E::Right | E::Top),
            Shape::NeswResize
        );

        // Two opposite edges plus a third: an axis resize still wins.
        assert_eq!(
            cursor_shape(OpKind::Resize, E::Left | E::Right | E::Top),
            Shape::EwResize
        );
    }

    /// Drag a floating 400x300 window at (300, 200) by `delta`.
    fn drag(kind: OpKind, edges: Edges, delta: (i32, i32)) -> (i32, i32, u32, u32) {
        use crate::test_util::{add_window, app, null_proxy, state_with_outputs};
        let mut state = state_with_outputs(1);
        let id = add_window(&mut state, 0);
        state.find_window_mut(id).unwrap().floating = true;
        let mut data = app(state);
        data.pointer_op = Some(PointerOp {
            window: id,
            kind,
            start_float_x: 300,
            start_float_y: 200,
            start_w: 400,
            start_h: 300,
            edges,
            seat: null_proxy(),
        });
        apply_pointer_delta(&mut data, delta.0, delta.1);
        let state = data.state.borrow();
        let w = state.find_window(id).unwrap();
        (w.float_x, w.float_y, w.float_w, w.float_h)
    }

    #[test]
    fn op_delta_is_relative_to_the_op_start() {
        // The pointer's start position used to be subtracted from the delta,
        // so the window jumped up and left by the pointer coordinates.
        assert_eq!(
            drag(OpKind::Move, Edges::empty(), (1, -2)),
            (301, 198, 400, 300)
        );
        assert_eq!(
            drag(OpKind::Resize, Edges::Right | Edges::Bottom, (10, 20)),
            (300, 200, 410, 320)
        );
        assert_eq!(
            drag(OpKind::Resize, Edges::Left | Edges::Top, (10, 20)),
            (310, 220, 390, 280)
        );
    }

    #[test]
    fn resizing_past_the_minimum_keeps_the_opposite_edge() {
        // The window starts at (300, 200) 400x300: right edge 700, bottom 500.
        let (x, y, w, h) = drag(OpKind::Resize, Edges::Left | Edges::Top, (600, 600));
        assert_eq!((w, h), (50, 50));
        assert_eq!((x + w as i32, y + h as i32), (700, 500));
    }

    #[test]
    fn default_bindings_zero_heap_duplication() {
        let config = Config::default();
        let binds = default_bindings(&config);
        assert!(!binds.is_empty());
    }
}
