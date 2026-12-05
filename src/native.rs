use anyhow::{Context, Result};
use global_hotkey::{
    GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState,
    hotkey::{Code, HotKey, Modifiers},
};
use gpui::{App, Window};
use objc2::runtime::AnyClass;
use objc2::{
    AllocAnyThread, DeclaredClass, MainThreadMarker, define_class, extern_class, extern_methods,
    msg_send, rc::Retained, sel,
};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSAutoresizingMaskOptions, NSBitmapImageRep,
    NSCellImagePosition, NSColor, NSDeviceRGBColorSpace, NSEvent, NSEventMask,
    NSEventModifierFlags, NSEventType, NSGlassEffectView, NSGlassEffectViewStyle, NSImage, NSMenu,
    NSScreen, NSStatusBar, NSStatusBarButton, NSStatusItem, NSVariableStatusItemLength, NSView,
    NSWindow, NSWindowStyleMask,
};
use objc2_foundation::{
    NSAppleEventManager, NSBundle, NSError, NSObject, NSPoint, NSRect, NSSize, NSString,
};
use objc2_quartz_core::{CALayer, kCACornerCurveContinuous};
use quick_pr::activity::Indicator;
use quick_pr::login_item::{self, LoginItemAction};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::cell::Cell;
use tray_icon::menu::{ContextMenu, Menu, MenuEvent, MenuId, MenuItem};
const CORNER_RADIUS: f64 = 22.;
thread_local! { static HAS_SHOWN: Cell<bool> = const { Cell::new(false) }; }
fn should_recenter(first: bool, center: (f64, f64), display: (f64, f64, f64, f64)) -> bool {
    first
        || center.0 < display.0
        || center.0 >= display.0 + display.2
        || center.1 < display.1
        || center.1 >= display.1 + display.3
}
pub fn mouse_button_pressed() -> bool {
    NSEvent::pressedMouseButtons() != 0
}
/// Keep the resident application out of the Dock and the application switcher.
pub fn prepare_app() {
    let mtm = MainThreadMarker::new().expect("Quick PR must start on the main thread");
    NSApplication::sharedApplication(mtm)
        .setActivationPolicy(NSApplicationActivationPolicy::Accessory);
}

/// Ordering out a nonactivating NSPanel returns key focus to the previous app.
pub fn hide_panel(window: &mut Window) {
    if let Some(native) = native_window(window) {
        native.orderOut(None);
    }
}

pub fn panel_visible(window: &Window) -> bool {
    native_window(window).is_some_and(|native| native.isVisible())
}

/// Keep the top edge in place while fitting content on the current display.
pub fn fit_panel_height(window: &Window, content_height: f64, cx: &mut App) {
    let Some(native) = native_window(window) else {
        return;
    };
    let Some(screen) = native.screen() else {
        return;
    };
    let visible = screen.visibleFrame();
    let mut frame = native.frame();
    let height = quick_pr::layout::panel_height(content_height, visible.size.height);
    if (frame.size.height - height).abs() < 1. {
        return;
    }
    frame.origin.y = (frame.origin.y + frame.size.height - height).clamp(
        visible.origin.y,
        visible.origin.y + visible.size.height - height,
    );
    frame.size.height = height;
    // AppKit synchronously calls GPUI's resize callback. Run outside the current
    // window update so that callback can borrow the window and update its layout.
    cx.foreground_executor()
        .spawn(async move { native.setFrame_display(frame, true) })
        .detach();
}

pub fn start_drag(window: &Window) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let Some(native) = native_window(window) else {
        return;
    };
    let Some(event) = NSApplication::sharedApplication(mtm).currentEvent() else {
        return;
    };
    native.setMovable(true);
    // AppKit returns immediately; hand off the original mouse-down event while
    // it is still being dispatched, before any queued mouse-up can arrive.
    native.performWindowDragWithEvent(&event);
}

/// Let AppKit composite a real glass surface beneath the transparent Metal view.
pub fn install_glass(window: &mut Window) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let Some(native) = native_window(window) else {
        return;
    };
    // GPUI's titlebar: None still sets Titled | FullSizeContentView, which
    // leaves an NSThemeFrame outline outside the glass. Use an actual borderless
    // panel, retaining NonactivatingPanel so typing does not activate the app.
    native.setStyleMask(
        NSWindowStyleMask::Borderless
            | NSWindowStyleMask::NonactivatingPanel
            | NSWindowStyleMask::Resizable,
    );
    native.setHasShadow(true);
    let Some(content) = native.contentView() else {
        return;
    };
    // Clip the Metal content with the same continuous curve AppKit uses for
    // glass. A separate GPUI circular radius produces a second visible edge.
    content.setWantsLayer(true);
    if let Some(layer) = content.layer() {
        layer.setCornerRadius(CORNER_RADIUS);
        layer.setCornerCurve(unsafe { kCACornerCurveContinuous });
        layer.setMasksToBounds(true);
    }
    if objc2::runtime::AnyClass::get(c"NSGlassEffectView").is_none() {
        window.set_background_appearance(gpui::WindowBackgroundAppearance::Blurred);
        return;
    }
    let glass = NSGlassEffectView::new(mtm);
    glass.setFrame(content.frame());
    glass.setCornerRadius(CORNER_RADIUS);
    glass.setStyle(NSGlassEffectViewStyle::Regular);
    glass.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );
    native.setOpaque(false);
    native.setBackgroundColor(Some(&NSColor::clearColor()));
    native.setContentView(Some(&glass));
    glass.setContentView(Some(&content));
    // GPUI seeds the outer AppKit frame's backing layer with alpha 0.0001.
    // Clearing NSWindow.backgroundColor does not clear that existing layer:
    // WindowServer still sees a rectangular surface and caches its shadow.
    if let Some(frame) = unsafe { glass.superview() } {
        frame.setWantsLayer(true);
        if let Some(layer) = frame.layer() {
            layer.setBackgroundColor(None);
            layer.setCornerRadius(CORNER_RADIUS);
            layer.setCornerCurve(unsafe { kCACornerCurveContinuous });
            layer.setMasksToBounds(true);
        }
    }
    glass.layoutSubtreeIfNeeded();
    native.invalidateShadow();

    window.refresh();
}

/// Position only when opening; expanding a visible conversation keeps its location.
pub fn show_panel(window: &mut Window, _cx: &mut App) {
    let Some(native) = native_window(window) else {
        window.activate_window();
        return;
    };
    if !native.isVisible() {
        position_on_cursor_display(&native);
    }
    // GPUI's WindowKind::PopUp is a nonactivating NSPanel. Making that panel key
    // accepts typing while the user's previous application remains active.
    native.makeKeyAndOrderFront(None);
    if let Ok(handle) = HasWindowHandle::window_handle(window)
        && let RawWindowHandle::AppKit(handle) = handle.as_raw()
    {
        // Wrapping the content in AppKit glass changes the window's responder;
        // keyboard events must continue to enter GPUI through its original view.
        let view = unsafe { handle.ns_view.cast::<NSView>().as_ref() };
        native.makeFirstResponder(Some(view));
    }
    window.refresh();
}

fn native_window(window: &Window) -> Option<Retained<NSWindow>> {
    MainThreadMarker::new()?;
    let handle = HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return None;
    };
    // GPUI supplies a live NSView pointer for this borrowed window handle. The
    // call is main-thread-only, and retaining its NSWindow keeps the result alive.
    let view = unsafe { handle.ns_view.cast::<NSView>().as_ref() };
    view.window()
}

fn position_on_cursor_display(window: &NSWindow) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let cursor = NSEvent::mouseLocation();
    let screen = NSScreen::screens(mtm)
        .into_iter()
        .find(|screen| {
            let frame = screen.frame();
            cursor.x >= frame.origin.x
                && cursor.x < frame.origin.x + frame.size.width
                && cursor.y >= frame.origin.y
                && cursor.y < frame.origin.y + frame.size.height
        })
        .or_else(|| NSScreen::mainScreen(mtm));
    let Some(screen) = screen else {
        return;
    };
    // AppKit uses logical points with a bottom-left origin for both screen and
    // window frames, including displays left of or below the primary display.
    let screen = screen.visibleFrame();
    let frame = window.frame();
    let first_show = HAS_SHOWN.with(|shown| !shown.replace(true));
    if !should_recenter(
        first_show,
        (
            frame.origin.x + frame.size.width / 2.,
            frame.origin.y + frame.size.height / 2.,
        ),
        (
            screen.origin.x,
            screen.origin.y,
            screen.size.width,
            screen.size.height,
        ),
    ) {
        return;
    }
    let padding = 20.0;
    let left = screen.origin.x + padding;
    let right = (screen.origin.x + screen.size.width - frame.size.width - padding).max(left);
    let bottom = screen.origin.y + padding;
    let top = (screen.origin.y + screen.size.height - frame.size.height - padding).max(bottom);
    let x = (screen.origin.x + (screen.size.width - frame.size.width) / 2.0).clamp(left, right);
    let y = (screen.origin.y + screen.size.height * 0.78 - frame.size.height).clamp(bottom, top);
    window.setFrameOrigin(NSPoint::new(x, y));
}

pub enum Event {
    Toggle { from_tray: bool },
    Refresh,
    Quit,
}

fn is_secondary_click(event_type: NSEventType, modifiers: NSEventModifierFlags) -> bool {
    event_type == NSEventType::RightMouseUp
        || (event_type == NSEventType::LeftMouseUp
            && modifiers.contains(NSEventModifierFlags::Control))
}

struct StatusButtonState {
    menu: Menu,
    presses: Cell<usize>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = objc2::MainThreadOnly]
    #[name = "QuickPRStatusButtonTarget"]
    #[ivars = StatusButtonState]
    struct StatusButtonTarget;

    impl StatusButtonTarget {
        #[unsafe(method(quickPRStatusButtonPressed:))]
        fn pressed(&self, button: &NSStatusBarButton) {
            let app = NSApplication::sharedApplication(MainThreadMarker::from(self));
            if let Some(event) = app.currentEvent()
                && is_secondary_click(event.r#type(), event.modifierFlags())
            {
                // Keep the menu off NSStatusItem so AppKit delivers primary clicks to this action.
                // The Menu owns this NSMenu for the duration of the call.
                let menu = unsafe { &*self.ivars().menu.ns_menu().cast::<NSMenu>() };
                let bounds = button.bounds();
                let bottom = if button.isFlipped() {
                    bounds.origin.y + bounds.size.height
                } else {
                    bounds.origin.y
                };
                menu.popUpMenuPositioningItem_atLocation_inView(
                    None,
                    NSPoint::new(bounds.origin.x, bottom),
                    Some(button),
                );
            } else {
                let presses = &self.ivars().presses;
                presses.set(presses.get() + 1);
            }
        }
    }
);

pub struct Shell {
    status_item: Retained<NSStatusItem>,
    button: Retained<NSStatusBarButton>,
    button_target: Retained<StatusButtonTarget>,
    keys: GlobalHotKeyManager,
    hotkey: Option<HotKey>,
    refresh: MenuId,
    quit: MenuId,
    show: MenuId,
    pub warning: Option<String>,
    dot: Retained<CALayer>,
    activity_signature: Option<(usize, Indicator, String)>,
}

fn status_icon() -> Result<Retained<NSImage>> {
    const SIDE: i32 = 36;
    // A null plane pointer asks AppKit to allocate packed RGBA storage.
    let bitmap = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(), std::ptr::null_mut(), SIDE as isize, SIDE as isize, 8, 4,
            true, false, NSDeviceRGBColorSpace, (SIDE * 4) as isize, 32,
        )
    }
    .context("Could not allocate the menu bar icon")?;
    let data = std::ptr::NonNull::new(bitmap.bitmapData())
        .context("Could not access the menu bar icon pixels")?;
    // The allocated bitmap contains SIDE rows of SIDE packed RGBA pixels.
    let rgba = unsafe { std::slice::from_raw_parts_mut(data.as_ptr(), (SIDE * SIDE * 4) as usize) };
    rgba.fill(0);
    for y in 0..SIDE {
        for x in 0..SIDE {
            let circle = [(10, 8), (10, 28), (27, 28)].iter().any(|(cx, cy)| {
                let r = (x - cx).pow(2) + (y - cy).pow(2);
                (6..=20).contains(&r)
            });
            let stem = (9..=11).contains(&x) && (12..=24).contains(&y);
            let branch = ((25..=27).contains(&x) && (13..=24).contains(&y))
                || ((16..=25).contains(&x) && (10..=12).contains(&y));
            let arrow = (14..=19).contains(&x) && (y - 11).abs() == x - 14;
            if circle || stem || branch || arrow {
                rgba[((y * SIDE + x) * 4 + 3) as usize] = 255;
            }
        }
    }
    let size = NSSize::new(18., 18.);
    bitmap.setSize(size);
    let image = NSImage::initWithSize(NSImage::alloc(), size);
    image.addRepresentation(&bitmap);
    image.setTemplate(true);
    Ok(image)
}

impl Shell {
    pub fn new() -> Result<Self> {
        let keys = GlobalHotKeyManager::new()?;
        let key = HotKey::new(Some(Modifiers::CONTROL | Modifiers::ALT), Code::KeyP);
        let (hotkey, warning) = match keys.register(key) {
            Ok(()) => (Some(key), None),
            Err(_) => (
                None,
                Some("⌃⌥P is already in use. Open Quick PR from the menu bar.".into()),
            ),
        };
        let show = MenuItem::new("Show / Hide Quick PR   ⌃⌥P", true, None);
        let refresh = MenuItem::new("Refresh", true, None);
        let quit = MenuItem::new("Quit Quick PR", true, None);
        let menu = Menu::with_items(&[&show, &refresh, &quit])?;
        // Keep the PR symbol as an adaptive template image. A separate color layer
        // preserves the activity dot's color without disabling macOS icon tinting.
        let mtm =
            MainThreadMarker::new().context("Menu bar indicator must run on the main thread")?;
        let icon = status_icon()?;
        let status_item =
            NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        let button = status_item
            .button(mtm)
            .context("Could not find the menu bar button")?;
        let target = mtm
            .alloc::<StatusButtonTarget>()
            .set_ivars(StatusButtonState {
                menu,
                presses: Cell::new(0),
            });
        // Retain the target in Shell because the AppKit button's target property is weak.
        let button_target: Retained<StatusButtonTarget> = unsafe { msg_send![super(target), init] };
        unsafe {
            button.setTarget(Some(&button_target));
            button.setAction(Some(sel!(quickPRStatusButtonPressed:)));
        }
        button.sendActionOn(NSEventMask::LeftMouseUp | NSEventMask::RightMouseUp);
        button.setImage(Some(&icon));
        button.setImagePosition(NSCellImagePosition::ImageLeft);
        button.setToolTip(Some(&NSString::from_str("Quick PR · ⌃⌥P")));
        button.setWantsLayer(true);
        let layer = button
            .layer()
            .context("Could not create menu bar backing layer")?;
        let dot = CALayer::layer();
        let bounds = button.bounds();
        dot.setFrame(NSRect::new(
            NSPoint::new(bounds.size.width - 8., 3.),
            NSSize::new(6., 6.),
        ));
        dot.setCornerRadius(3.);
        dot.setZPosition(10.);
        dot.setHidden(true);
        layer.addSublayer(&dot);
        Ok(Self {
            status_item,
            button,
            button_target,
            keys,
            hotkey,
            show: show.id().clone(),
            refresh: refresh.id().clone(),
            quit: quit.id().clone(),
            warning,
            dot,
            activity_signature: None,
        })
    }
    pub fn activity(&mut self, count: usize, indicator: Indicator, tooltip: String) {
        let signature = (count, indicator, tooltip);
        if self.activity_signature.as_ref() == Some(&signature) {
            return;
        }
        // The title extends to the right; keep the dot anchored to the PR symbol.
        let title = if count > 0 {
            format!(" {count}")
        } else {
            String::new()
        };
        self.button.setTitle(&NSString::from_str(&title));
        let color = match indicator {
            Indicator::Quiet => None,
            Indicator::New => Some((0.18, 0.58, 1.)),
            Indicator::Ready => Some((0.20, 0.80, 0.43)),
            Indicator::Problem => Some((1., 0.29, 0.27)),
        };
        if let Some((r, g, b)) = color {
            let color = NSColor::colorWithSRGBRed_green_blue_alpha(r, g, b, 1.);
            self.dot.setBackgroundColor(Some(&color.CGColor()));
        }
        self.dot.setHidden(color.is_none());
        self.button
            .setToolTip(Some(&NSString::from_str(&signature.2)));
        self.activity_signature = Some(signature);
    }
    pub fn poll(&self) -> Vec<Event> {
        let mut events: Vec<_> = (0..self.button_target.ivars().presses.replace(0))
            .map(|_| Event::Toggle { from_tray: true })
            .collect();
        for event in GlobalHotKeyEvent::receiver().try_iter() {
            if self.hotkey.is_some_and(|k| k.id() == event.id)
                && event.state == HotKeyState::Pressed
            {
                events.push(Event::Toggle { from_tray: false });
            }
        }
        for event in MenuEvent::receiver().try_iter() {
            if event.id == self.show {
                events.push(Event::Toggle { from_tray: true });
            } else if event.id == self.refresh {
                events.push(Event::Refresh);
            } else if event.id == self.quit {
                events.push(Event::Quit);
            }
        }
        events
    }
    fn tray_anchor(&self) -> Option<(NSRect, Retained<NSScreen>)> {
        let button = &self.button;
        let window = button.window()?;
        let rect = button.convertRect_toView(button.bounds(), None);
        Some((window.convertRectToScreen(rect), window.screen()?))
    }

    pub fn show_at_menu(&self, window: &mut Window, cx: &mut App, from_tray: bool) {
        show_panel(window, cx);
        let Some(native) = native_window(window) else {
            return;
        };
        let anchor = if from_tray { self.tray_anchor() } else { None };
        // Status button and panel frames are both in AppKit screen points.
        let (center_x, top, visible) = if let Some((button, screen)) = anchor {
            let visible = screen.visibleFrame();
            (
                button.origin.x + button.size.width / 2.,
                button.origin.y.min(visible.origin.y + visible.size.height),
                visible,
            )
        } else if let Some(screen) = native.screen() {
            let visible = screen.visibleFrame();
            (
                NSEvent::mouseLocation().x,
                visible.origin.y + visible.size.height,
                visible,
            )
        } else {
            return;
        };
        let frame = native.frame();
        let x = (center_x - frame.size.width / 2.).clamp(
            visible.origin.x,
            (visible.origin.x + visible.size.width - frame.size.width).max(visible.origin.x),
        );
        let y = (top - frame.size.height - 8.).max(visible.origin.y);
        native.setFrameOrigin(NSPoint::new(x, y));
    }
}
impl Drop for Shell {
    fn drop(&mut self) {
        NSStatusBar::systemStatusBar().removeStatusItem(&self.status_item);
        if let Some(key) = self.hotkey {
            let _ = self.keys.unregister(key);
        }
    }
}

extern_class!(
    #[unsafe(super(NSObject))]
    #[derive(PartialEq, Eq, Hash, Debug)]
    struct SMAppService;
);

impl SMAppService {
    extern_methods!(
        #[unsafe(method(mainAppService))]
        fn main_app() -> Retained<Self>;

        #[unsafe(method(status))]
        fn status(&self) -> isize;

        #[unsafe(method(registerAndReturnError:_))]
        fn register_login_item(&self) -> std::result::Result<(), Retained<NSError>>;

        #[unsafe(method(unregisterAndReturnError:_))]
        fn unregister_login_item(&self) -> std::result::Result<(), Retained<NSError>>;
    );
}

pub enum LoginItemSync {
    Updated,
    NeedsApproval,
    NotInstalledApp,
    Unsupported,
    Failed(String),
}

/// Register or remove this app as a macOS login item. Only the installed `.app` can register.
pub fn sync_login_item(enabled: bool) -> LoginItemSync {
    let path = NSBundle::mainBundle().bundlePath().to_string();
    if !login_item::is_app_bundle(&path) {
        return LoginItemSync::NotInstalledApp;
    }
    let Some(service) = login_service() else {
        return LoginItemSync::Unsupported;
    };
    match login_item::login_item_action(enabled, service.status() as i32) {
        LoginItemAction::Keep => LoginItemSync::Updated,
        LoginItemAction::NeedsApproval => LoginItemSync::NeedsApproval,
        LoginItemAction::Register => apply_login_change(&service, true),
        LoginItemAction::Unregister => apply_login_change(&service, false),
    }
}

fn apply_login_change(service: &SMAppService, register: bool) -> LoginItemSync {
    let result = if register {
        service.register_login_item()
    } else {
        service.unregister_login_item()
    };
    match result {
        Ok(()) if register => match login_item::login_item_action(true, service.status() as i32) {
            LoginItemAction::NeedsApproval => LoginItemSync::NeedsApproval,
            LoginItemAction::Keep => LoginItemSync::Updated,
            LoginItemAction::Register | LoginItemAction::Unregister => {
                LoginItemSync::Failed("Could not update open at login.".into())
            }
        },
        Ok(()) => LoginItemSync::Updated,
        Err(error) => {
            let message = error.localizedDescription().to_string();
            LoginItemSync::Failed(if message.is_empty() {
                "Could not update open at login.".into()
            } else {
                format!("Could not update open at login: {message}")
            })
        }
    }
}

fn login_service() -> Option<Retained<SMAppService>> {
    load_service_management();
    AnyClass::get(c"SMAppService")?;
    Some(SMAppService::main_app())
}

fn load_service_management() {
    unsafe extern "C" {
        fn dlopen(path: *const std::ffi::c_char, mode: i32) -> *mut std::ffi::c_void;
    }
    const RTLD_LAZY: i32 = 1;
    const RTLD_GLOBAL: i32 = 8;
    let path = c"/System/Library/Frameworks/ServiceManagement.framework/ServiceManagement";
    unsafe {
        dlopen(path.as_ptr(), RTLD_LAZY | RTLD_GLOBAL);
    }
}

/// Login items launch the app with `kAEOpenApplication` / `keyAELaunchedAsLogInItem`.
/// That event is still current during `applicationDidFinishLaunching`.
pub fn launched_at_login() -> bool {
    if std::env::args().any(|arg| arg == "--background") {
        return true;
    }
    let Some(event) = NSAppleEventManager::sharedAppleEventManager().currentAppleEvent() else {
        return false;
    };
    let property = event
        .paramDescriptorForKeyword(login_item::PROP_DATA)
        .map(|descriptor| descriptor.enumCodeValue());
    login_item::is_login_launch(Some(event.eventID()), property)
}

pub fn notify(message: String) {
    std::thread::spawn(move || {
        let _ = std::process::Command::new("/usr/bin/osascript").args(["-e", "on run argv\ndisplay notification (item 1 of argv) with title \"Quick PR\"\nend run", &message]).output();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_secondary_clicks_open_the_status_menu() {
        assert!(!is_secondary_click(
            NSEventType::LeftMouseUp,
            NSEventModifierFlags::empty()
        ));
        assert!(is_secondary_click(
            NSEventType::RightMouseUp,
            NSEventModifierFlags::empty()
        ));
        assert!(is_secondary_click(
            NSEventType::LeftMouseUp,
            NSEventModifierFlags::Control
        ));
    }

    #[test]
    fn status_icon_is_an_eighteen_point_template() {
        let image = status_icon().unwrap();
        assert!(image.isTemplate());
        assert_eq!(image.size(), NSSize::new(18., 18.));
    }

    #[test]
    fn login_service_reports_a_known_status_without_registering() {
        let service = login_service().expect("SMAppService is available on this Mac");
        let class = AnyClass::get(c"SMAppService").expect("SMAppService");
        assert!(class.class_method(objc2::sel!(mainAppService)).is_some());
        assert!(class.instance_method(objc2::sel!(status)).is_some());
        assert!(
            class
                .instance_method(objc2::sel!(registerAndReturnError:))
                .is_some()
        );
        assert!(
            class
                .instance_method(objc2::sel!(unregisterAndReturnError:))
                .is_some()
        );
        let status = service.status();
        assert!(
            (0..=3).contains(&status),
            "unexpected SMAppService status {status}"
        );
    }
}
