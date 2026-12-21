# Wayland/River Compatibility Notes

streamwm is a Wayland client that owns river window-management policy through
`river-window-management-v1` version 4. River remains the compositor. streamwm
must obey river's manage/render state split or river may raise protocol errors.

## Protocol Objects

- `river_window_manager_v1`: one global, bound at startup. Drives manage/render
  sequences.
- `river_window_v1`: one object per managed toplevel/Xwayland window.
- `river_output_v1`: one logical output. Each output is matched to a `wl_output`
  through the `river_output_v1.wl_output` global id.
- `river_seat_v1`: one input seat. Used for keyboard focus and pointer events.
- `river_xkb_bindings_v1`: optional. Used for compositor-owned keybindings.
- `river_layer_shell_v1`: optional. Binding it tells river this WM supports
  layer shell clients such as bars/backgrounds.

## Sequence Rules

River splits state into two groups:

- Window-management state: `propose_dimensions`, `focus_window`,
  `clear_focus`, `close`, `fullscreen`, `exit_fullscreen`, `use_ssd`,
  `use_csd`, keybinding enable/disable.
- Render state: `hide`, `show`, `set_borders`, node position/order.

Window-management requests are legal only between `manage_start` and
`manage_finish`.

Render requests are legal between `manage_start` and `manage_finish`, or between
`render_start` and `render_finish`.

Current streamwm flow:

1. `manage_start`
2. Recompute tag occupancy/focus.
3. Hide all windows to avoid river's default "new windows are shown" behavior.
4. Apply deferred close/fullscreen/decoration requests.
5. Set layer-shell default output once.
6. Focus the selected window for every seat.
7. Propose dimensions for visible tiled windows.
8. Enable keybindings.
9. `manage_finish`
10. `render_start`
11. Create render nodes once.
12. Position visible windows, set borders, show visible windows, hide the rest.
13. `render_finish`

## Tag And Output Model

Tags are global and shared across outputs. Each tag is owned by at most one
output, and a window stores:

- `tag`: global tag id `0..=8` (displayed `1..=9`)
- its output is derived from the tag's owner

An output shows a single active tag. Focusing an unassigned tag creates
(assigns) it on the focused output; focusing a tag owned by another output
switches focus to that output and shows the tag there. When an output is
removed, its tags migrate to the first remaining output.

Layout, focus cycling, owned/occupied masks, status snapshots, and floating
visibility all derive a window's output from its tag's owner.

New windows are assigned to the focused output's active tag before the first
manage pass. This prevents a new window from appearing on the wrong tag/output.

## Output Names

river sends `river_output_v1.wl_output { name }`, where `name` is the Wayland
registry global id. streamwm binds that exact `wl_output`, listens for
`wl_output.name`, then stores names such as `eDP-1` or `DP-1`.

The status/control command `focus_output` depends on these names. Without this
binding, only fallback names like `output-0` exist.

## Decoration Policy

`Config.use_ssd` maps to river `use_ssd`/`use_csd` during manage sequences.
river ignores `use_ssd` for clients that only support CSD, which is compliant
with the protocol. `set_capabilities` advertises fullscreen, minimize
and window menu (the `xdg_toplevel`/`xdg-decoration` capabilities toolkits such
as GTK, Libadwaita and Qt check before drawing their header bar buttons);
maximize is not advertised because `maximize_requested` is ignored.

## Cursor policy

river v4 shows the cursor the WM sets on the seat's `wl_pointer` whenever no
client has pointer focus, which is the whole time an interactive operation runs.
streamwm binds the `wl_seat` named by `river_seat_v1.wl_seat`, takes a
`wl_pointer`, and uses `wp_cursor_shape_v1` to show `move` for `Mod`+drag and the
resize shape matching the dragged edges (from the pointer binding or the
window's own `pointer_resize_requested`); the shape is reset to `default` when
the op ends. Without cursor-shape support it sets a null cursor surface instead.

## Ids, portals and foreign toplevels

`river_window_v1.identifier` (v4) is the compositor-assigned id that matches
`ext_foreign_toplevel_handle_v1.identifier`, the key toolkits use to tie an XDG
portals `AppInfo`/`ParentWindow` (a dialog parented through a portal instead of
`xdg_toplevel.set_parent`) back to a toplevel. streamwm does not forward
identifiers to clients yet; portal-parented dialogs are not linked to their
parent window (no overlay placement).

## Known Gaps

- `dimensions_hint` is used for floating resize and overlay sizing only; presentation hints and client-driven maximize are ignored.
- Status socket is private only by filesystem path under `XDG_RUNTIME_DIR`; keep `allow_spawn = false` if untrusted local processes can reach it.
