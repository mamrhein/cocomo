// ---------------------------------------------------------------------------
// Copyright:   (c) 2027 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Test-only helpers shared by the GUI unit tests.
//!
//! The production window opener mounts a Base root asynchronously, while
//! unit tests need a window ready in the same turn. These helpers mount the
//! same root in a synchronous test window and return the content entity.

use gpui::{
    AnyWindowHandle, App, Context, Entity, Render, TestAppContext, Window,
    WindowOptions, base::Root,
};

/// Open a synchronous test window and return its handle and content view.
pub(crate) fn open_window<V>(
    cx: &mut TestAppContext,
    options: WindowOptions,
    build: impl FnOnce(&mut Window, &mut App) -> Entity<V>,
) -> (AnyWindowHandle, Entity<V>)
where
    V: Render + 'static,
{
    let mut content = None;
    let build_root = |window: &mut Window, cx: &mut Context<Root>| {
        let view = build(window, cx);
        content = Some(view.clone());
        Root::new(view, window, cx)
    };
    let window = match options.window_bounds {
        Some(bounds) => cx.open_window(bounds.get_bounds().size, build_root),
        None => cx.add_window(build_root),
    };
    let view = content.expect("the window builder ran");
    (window.into(), view)
}
