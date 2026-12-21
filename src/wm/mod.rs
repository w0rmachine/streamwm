//! Window management state transition handlers (`manage` and `render` sequences).
//!
//! Enforces River compositor protocol requirements:
//! - Window management state operations (`propose_dimensions`, `focus_window`, `close`, `fullscreen`, `use_ssd`/`use_csd`, binding enable/disable) occur strictly inside `manage_start`/`manage_finish`.
//! - Rendering state operations (`set_position`, `place_top`, `set_borders`, `show`, `hide`) occur inside `render_start`/`render_finish`.

pub mod layout;
pub mod spawn;

use crate::connection::AppData;
use crate::protocols::wm::river_window_manager_v1::RiverWindowManagerV1;

/// Executes a River manage sequence: processes pointer operations, applies queued window closing/fullscreen requests,
/// routes keyboard seat focus, computes tiling layout geometries, proposes window content dimensions,
/// enables/disables hotkeys based on modal resize state, and warps pointer cursor on cross-output switches.
pub fn on_manage_start(data: &mut AppData, wm: &RiverWindowManagerV1) {
    let started = std::time::Instant::now();
    log::trace!("manage_start");

    // This pass applies everything changed so far, so no further one is needed.
    data.state.borrow_mut().pending_apply = false;

    // Process queued interactive pointer operations (op_start_pointer /
    // op_end) which must be issued inside a manage sequence.
    crate::bindings::process_pointer_ops(data);

    {
        let mut state = data.state.borrow_mut();
        for output_idx in 0..state.outputs.len() {
            state.refocus_output(output_idx);
        }
    }

    // Newly created windows are shown by default in the river protocol. Keep
    // them hidden until the render sequence shows the final visible set.
    {
        let mut state = data.state.borrow_mut();
        for window in state.windows.iter_mut().filter(|w| w.shown.is_none()) {
            window.set_shown(false);
        }
    }

    // Apply deferred close requests (window management state, so this must
    // happen inside a manage sequence).
    let pending_close = std::mem::take(&mut data.pending_close);
    {
        let state = data.state.borrow();
        for fid in pending_close {
            if let Some(w) = state.find_window(fid) {
                w.proxy.close();
            }
        }
    }

    // Apply pending fullscreen state changes (window management state).
    {
        let mut state = data.state.borrow_mut();
        let outputs: Vec<_> = state
            .outputs
            .iter()
            .map(|output| output.proxy.clone())
            .collect();
        // Resolved per window before the mutable loop.
        let targets: Vec<Option<usize>> = state
            .windows
            .iter()
            .map(|w| state.window_output(w))
            .collect();
        for (w, target) in state.windows.iter_mut().zip(targets) {
            if !w.caps_set {
                // Advertise the capabilities CSD apps check before drawing their
                // header-bar buttons. Maximize is left out: a tiling WM has no
                // distinct maximized state, so the button would do nothing.
                use crate::protocols::wm::river_window_v1::Capabilities;
                let caps =
                    Capabilities::Fullscreen | Capabilities::Minimize | Capabilities::WindowMenu;
                w.proxy.set_capabilities(caps);
                w.caps_set = true;
            }

            if w.ssd_applied != Some(data.config.use_ssd) {
                if data.config.use_ssd {
                    w.proxy.use_ssd();
                } else {
                    w.proxy.use_csd();
                }
                w.ssd_applied = Some(data.config.use_ssd);
            }

            if w.fullscreen != w.fullscreen_applied {
                if w.fullscreen {
                    if let Some(output) = target.and_then(|o| outputs.get(o)) {
                        w.proxy.fullscreen(output);
                        // Inform the app so CSD titlebars update.
                        w.proxy.inform_fullscreen();
                        w.fullscreen_applied = true;
                    }
                } else {
                    w.proxy.exit_fullscreen();
                    w.proxy.inform_not_fullscreen();
                    w.fullscreen_applied = false;
                }
            }
        }
    }

    // Set a default layer-shell output once (required so clients with no
    // explicit output preference can map their surfaces).
    if !data.layer_default_set {
        let state = data.state.borrow();
        if let Some(out) = state.outputs.first() {
            if let Some(layer) = &out.layer {
                layer.set_default();
                data.layer_default_set = true;
            }
        }
    }

    // Route keyboard focus to the focused window of the focused output.
    {
        let mut state = data.state.borrow_mut();
        let focused = state
            .active_output()
            .and_then(|o| state.outputs[o].focused_window)
            .and_then(|fid| state.find_window(fid))
            .map(|w| (w.id, w.proxy.clone()));
        let (focused_id, focused_proxy) = focused.unzip();
        for seat in state.seats.iter_mut() {
            if !seat.take_focus_request(focused_id) {
                continue;
            }
            if let Some(ref proxy) = focused_proxy {
                seat.proxy.focus_window(proxy);
            } else {
                seat.proxy.clear_focus();
            }
        }
    }

    // Compute geometries (immutable borrow), then propose (mutable borrow).
    let geometries = {
        let state = data.state.borrow();
        layout::compute_all(&state, &data.config)
    };

    {
        let mut state = data.state.borrow_mut();
        let mut proposed = 0usize;
        for (wid, geom) in &geometries {
            if geom.width == 0 || geom.height == 0 {
                continue;
            }
            if let Some(window) = state.find_window_mut(*wid) {
                // Tiled windows fill their cell exactly — never clamp to the
                // app's min/max hints (those apply to floating resize only).
                // Fullscreen windows are sized by river, not the tiling cell,
                // so skip proposing and clear any stale bound so the app is
                // not constrained after leaving fullscreen.
                if window.fullscreen {
                    window.proxy.set_dimension_bounds(0, 0);
                    continue;
                }
                // Propose unconditionally: a window can be re-shown after its
                // app committed a size of its own (CSD margins, session
                // restore), and river only re-configures a window when the
                // manage sequence carrying that configure also proposes
                // dimensions — otherwise the stale size sticks and the window
                // overflows its tile.
                window
                    .proxy
                    .set_dimension_bounds(geom.width as i32, geom.height as i32);
                window
                    .proxy
                    .propose_dimensions(geom.width as i32, geom.height as i32);
                proposed += 1;
            }
        }
        // Propose dimensions for floating windows (their float_w/float_h, set
        // by interactive resize).
        for window in state.windows.iter_mut().filter(|w| w.floating) {
            if window.float_auto {
                // Zero lets the window pick; its answer is the next
                // `dimensions` event.
                window.proxy.propose_dimensions(0, 0);
                proposed += 1;
                continue;
            }
            if window.float_w > 0 && window.float_h > 0 {
                let (w, h) = clamp_to_hints(
                    window.float_w,
                    window.float_h,
                    window.min_width,
                    window.min_height,
                    window.max_width,
                    window.max_height,
                );
                window.proxy.propose_dimensions(w as i32, h as i32);
                proposed += 1;
            }
        }
        log::debug!("manage proposed {proposed} window dimensions");
    }

    // Inform windows of their tiled state so CSD can suppress drop shadows on
    // tiled edges. Tiled windows report all edges (they sit in the layout);
    // floating windows report none.
    {
        use crate::protocols::wm::river_window_v1::Edges;
        let mut state = data.state.borrow_mut();
        for w in state.windows.iter_mut() {
            // A window in the tiling layout stays tiled while its tag is
            // inactive. Reporting it untiled on every tag switch makes CSD apps
            // re-layout (restore shadow margins, reclaim border) while hidden,
            // which resizes the window behind the WM's back.
            let is_tiled = !w.floating && !w.fullscreen;
            if w.tiled_applied == Some(is_tiled) {
                continue;
            }
            let edges = if is_tiled {
                Edges::Top | Edges::Bottom | Edges::Left | Edges::Right
            } else {
                Edges::empty()
            };
            w.proxy.set_tiled(edges);
            w.tiled_applied = Some(is_tiled);
        }
    }

    // Enable keybindings that were created before this manage sequence.
    // Resize-mode bindings (h/l/arrows/Escape, bound with the `none` modifier)
    // are only enabled while resize mode is active; otherwise they would
    // swallow those plain keys everywhere.
    let resize_mode = data.state.borrow().resize_mode;
    // Sent only when the mode changes or a seat added bindings.
    let update_bindings = data.bindings_applied != Some(resize_mode);
    data.bindings_applied = Some(resize_mode);
    for (binding, action, _) in data.bindings.iter().filter(|_| update_bindings) {
        if crate::bindings::is_resize_binding(action) {
            if resize_mode {
                binding.enable();
            } else {
                binding.disable();
            }
        } else {
            binding.enable();
        }
    }
    for (binding, _, _) in data.pointer_bindings.iter().filter(|_| update_bindings) {
        binding.enable();
    }

    // Warp the pointer to the target output after a keyboard-driven output or
    // cross-output tag focus, so focus-follows-mouse does not snap focus back
    // to the output the pointer is still on.
    if let Some(target) = data.pending_pointer_warp.take() {
        let state = data.state.borrow();
        if let Some((cx, cy)) = warp_point(&state, &geometries, target) {
            for seat in state.seats.iter() {
                seat.proxy.pointer_warp(cx, cy);
            }
        }
    }

    wm.manage_finish();
    log::debug!("manage_start finished in {:?}", started.elapsed());
}

/// Where to put the pointer when focus moves to output `idx`: on its focused
/// window, since entering any other window would focus that one instead.
fn warp_point(
    state: &crate::state::State,
    tiles: &[(u32, layout::Geometry)],
    idx: usize,
) -> Option<(i32, i32)> {
    let output = state.outputs.get(idx)?;
    let focused = output.focused_window.and_then(|id| state.find_window(id));
    let (x, y, width, height) = match focused {
        Some(w) if w.fullscreen => (output.x, output.y, output.width, output.height),
        Some(w) if w.floating => (w.float_x, w.float_y, w.float_w, w.float_h),
        Some(w) => tiles
            .iter()
            .find(|(id, _)| *id == w.id)
            .map(|(_, g)| (g.x, g.y, g.width, g.height))?,
        None => (output.x, output.y, output.width, output.height),
    };
    Some((x + width as i32 / 2, y + height as i32 / 2))
}

/// Clamp proposed dimensions to the app's preferred min/max (`dimensions_hint`
/// values), treating 0 as "no preference".
pub(crate) fn clamp_to_hints(
    width: u32,
    height: u32,
    min_width: u32,
    min_height: u32,
    max_width: u32,
    max_height: u32,
) -> (u32, u32) {
    let clamp_dim = |v: u32, min: u32, max: u32| -> u32 {
        let mut out = v;
        if min > 0 {
            out = out.max(min);
        }
        if max > 0 {
            out = out.min(max);
        }
        out
    };
    (
        clamp_dim(width, min_width, max_width),
        clamp_dim(height, min_height, max_height),
    )
}

/// Handle a render sequence: ensure nodes exist, position windows, set
/// borders, and hide/show.
pub fn on_render_start(data: &mut AppData, wm: &RiverWindowManagerV1) {
    let started = std::time::Instant::now();
    log::trace!("render_start");

    // Ensure visible windows have their render node (get_node, once). Nodes of
    // windows no longer on an active tag are released first, so this stays
    // legal when a window becomes visible again.
    {
        let mut state = data.state.borrow_mut();
        state.release_hidden_nodes();

        if let Some(qh) = data.qh.clone() {
            let visible: Vec<bool> = state
                .windows
                .iter()
                .map(|window| state.window_is_visible(window))
                .collect();
            for (window, visible) in state.windows.iter_mut().zip(visible) {
                if window.node.is_none() && visible {
                    window.node = Some(window.proxy.get_node(&qh, ()));
                }
            }
        }
    }

    let focused = {
        let state = data.state.borrow();
        state
            .active_output()
            .and_then(|o| state.outputs[o].focused_window)
    };
    layout::render_all_run(&mut data.state.borrow_mut(), &data.config, focused);

    wm.render_finish();

    // Refresh the status snapshot for the socket server.
    crate::status::refresh_snapshot(data);
    log::debug!("render_start finished in {:?}", started.elapsed());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointer_warps_onto_the_focused_window() {
        use crate::test_util::{add_window, state_with_outputs};
        let mut state = state_with_outputs(2);
        let config = crate::config::Config::default();
        let point =
            |s: &crate::state::State| warp_point(s, &layout::compute_all(s, &config), 1).unwrap();
        assert_eq!(point(&state), (1500, 300), "empty output: its centre");

        add_window(&mut state, 1);
        let stack = add_window(&mut state, 1);
        state.focus_window(1, stack);
        assert!(point(&state).0 > 1550, "in the stack, not on the master");
    }

    #[test]
    fn render_state_is_tracked_across_passes() {
        use crate::test_util::{add_window, app, null_proxy, state_with_outputs};
        let mut state = state_with_outputs(1);
        let a = add_window(&mut state, 0);
        let mut data = app(state);
        let shown = |data: &AppData| data.state.borrow().find_window(a).unwrap().shown;

        on_manage_start(&mut data, &null_proxy());
        assert_eq!(shown(&data), Some(false), "hidden until the first render");
        assert_eq!(data.bindings_applied, Some(false));
        on_render_start(&mut data, &null_proxy());
        assert_eq!(shown(&data), Some(true));
        on_manage_start(&mut data, &null_proxy());
        assert_eq!(shown(&data), Some(true), "a later pass does not hide it");

        data.state.borrow_mut().focus_tag(0, 1);
        on_manage_start(&mut data, &null_proxy());
        on_render_start(&mut data, &null_proxy());
        assert_eq!(shown(&data), Some(false));
    }

    #[test]
    fn a_manage_pass_consumes_the_pending_request() {
        use crate::test_util::{app, null_proxy, state_with_outputs};
        let mut state = state_with_outputs(1);
        state.focus_tag(0, 2);
        assert!(state.pending_apply);
        let mut data = app(state);
        on_manage_start(&mut data, &null_proxy());
        assert!(!data.state.borrow().pending_apply, "no second pass");
    }

    #[test]
    fn fullscreen_ends_when_its_output_is_removed() {
        use crate::test_util::{add_window, app, null_proxy, state_with_outputs};
        for outputs in [1, 2] {
            let mut state = state_with_outputs(outputs);
            let id = add_window(&mut state, outputs - 1);
            let w = state.find_window_mut(id).unwrap();
            w.fullscreen = true;
            w.fullscreen_applied = true;
            state.remove_output(outputs - 1);

            let mut data = app(state);
            on_manage_start(&mut data, &null_proxy());
            let state = data.state.borrow();
            let w = state.find_window(id).unwrap();
            assert!(!w.fullscreen && !w.fullscreen_applied, "{outputs} outputs");
        }
    }

    #[test]
    fn clamp_to_hints_respects_min_max_and_zero_preference() {
        // No hints (all zero) -> unchanged.
        assert_eq!(clamp_to_hints(100, 200, 0, 0, 0, 0), (100, 200));

        // Min only.
        assert_eq!(clamp_to_hints(50, 50, 100, 0, 0, 0), (100, 50));

        // Max only.
        assert_eq!(clamp_to_hints(500, 50, 0, 0, 300, 0), (300, 50));

        // Both min and max.
        assert_eq!(clamp_to_hints(400, 300, 200, 200, 800, 600), (400, 300));
        assert_eq!(clamp_to_hints(50, 900, 200, 200, 800, 600), (200, 600));
    }
}
