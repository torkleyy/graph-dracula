//! On macOS, **Quit** in the menu ends the program at once, without a question about rows that are not saved.

#[cfg(not(target_os = "macos"))]
pub fn ask_first(_: bool) {}

/// Lets **Quit** and ⌘Q close the window for as long as there is something to ask, since the window can do that.
#[cfg(target_os = "macos")]
pub fn ask_first(ask: bool) {
    use objc2::{MainThreadMarker, sel};
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

    static ASKS: AtomicBool = AtomicBool::new(false);
    let Some(main) = MainThreadMarker::new().filter(|_| ASKS.load(Relaxed) != ask) else { return };
    let app = objc2_app_kit::NSApplication::sharedApplication(main);
    // There is only one that is no dialog. It gets the message itself, as otherwise only an active window would.
    let window = app.windows().iter().find(|w| w.canBecomeMainWindow());
    let (Some(bar), Some(window)) = (app.mainMenu(), window) else { return };
    let (end, close) = (sel!(terminate:), sel!(performClose:));
    let (from, to) = if ask { (end, close) } else { (close, end) };
    for menu in (0..bar.numberOfItems()).filter_map(|i| bar.itemAtIndex(i)?.submenu()) {
        for item in (0..menu.numberOfItems()).filter_map(|i| menu.itemAtIndex(i)) {
            if item.action() == Some(from) {
                // SAFETY: the application and its windows have these methods, which take the sender.
                unsafe {
                    item.setAction(Some(to));
                    item.setTarget(ask.then_some(&window));
                }
            }
        }
    }
    ASKS.store(ask, Relaxed);
}
