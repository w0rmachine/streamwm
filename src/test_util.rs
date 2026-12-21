//! Shared helpers for unit tests that need Wayland proxies but no compositor.

use std::cell::RefCell;
use std::rc::Rc;

use crate::config::Config;
use crate::connection::AppData;
use crate::state::{Output, State, Window};

/// A proxy on a client backend with nothing on the other end: requests sent
/// through it are dropped. All proxies share the null object id.
pub fn null_proxy<P: wayland_client::Proxy>() -> P {
    thread_local! {
        static CONN: wayland_client::Connection = wayland_client::Connection::from_backend(
            wayland_backend::rs::client::Backend::connect(
                std::os::unix::net::UnixStream::pair().unwrap().0,
            )
            .unwrap(),
        );
    }
    P::from_id(
        &CONN.with(|c| c.clone()),
        wayland_client::backend::ObjectId::null(),
    )
    .unwrap()
}

/// `n` side-by-side 1000x600 outputs; output `i` shows tag `i`.
pub fn state_with_outputs(n: usize) -> State {
    let mut state = State::new(0.55);
    for i in 0..n {
        let mut out = Output::new(null_proxy());
        out.x = 1000 * i as i32;
        out.width = 1000;
        out.height = 600;
        state.outputs.push(out);
        state.assign_initial_tag(i);
    }
    state
}

/// Add a tiled window on `tag`, returning its id.
pub fn add_window(state: &mut State, tag: usize) -> u32 {
    let window = Window::new(null_proxy(), tag);
    let id = window.id;
    state.windows.push(window);
    id
}

/// App data around `state` with the default config and no `wm` global.
pub fn app(state: State) -> AppData {
    AppData::new(Rc::new(RefCell::new(state)), Rc::new(Config::default()))
}
