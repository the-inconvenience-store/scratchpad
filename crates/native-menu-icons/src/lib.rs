//! Small macOS bridge for assigning SF Symbols to native application menu items.
//!
//! GPUI's public `MenuItem` model does not currently expose AppKit's `image`
//! property. Keeping the Objective-C interaction in this leaf crate gives the
//! main application a safe, title-based API while leaving GPUI responsible for
//! menu construction, actions, and keyboard shortcuts.

use std::{ffi::CStr, os::raw::c_char};

use cocoa::{
    appkit::NSApp,
    base::{id, nil},
    foundation::NSString,
};
use objc::{class, msg_send, sel, sel_impl};

/// An AppKit menu-item title and the SF Symbol that should accompany it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MenuIcon {
    pub title: &'static str,
    pub symbol: &'static str,
}

/// Apply SF Symbols to matching items in the application's current main menu.
///
/// GPUI installs the menu synchronously, so this should be called immediately
/// after `App::set_menus`. Unknown titles and unavailable symbols are ignored.
pub fn apply(icons: &[MenuIcon]) {
    // SAFETY: GPUI invokes menu installation on the macOS main thread. All
    // Objective-C objects are owned by AppKit, queried synchronously, and never
    // retained beyond this call. Temporary NSStrings are released explicitly.
    unsafe {
        let application = NSApp();
        let menu: id = msg_send![application, mainMenu];
        if menu != nil {
            apply_to_menu(menu, icons);
        }
    }
}

unsafe fn apply_to_menu(menu: id, icons: &[MenuIcon]) {
    // SAFETY: `menu` is a live NSMenu obtained from AppKit.
    let count: usize = unsafe { msg_send![menu, numberOfItems] };
    for index in 0..count {
        // SAFETY: `index` is bounded by NSMenu.numberOfItems.
        let item: id = unsafe { msg_send![menu, itemAtIndex:index] };
        if item == nil {
            continue;
        }

        if let Some(title) = unsafe { menu_item_title(item) }
            && let Some(icon) = icons.iter().find(|icon| icon.title == title.as_str())
        {
            unsafe { set_symbol(item, icon.symbol, icon.title) };
        }

        // SAFETY: NSMenuItem.submenu returns nil or a live NSMenu owned by AppKit.
        let submenu: id = unsafe { msg_send![item, submenu] };
        if submenu != nil {
            unsafe { apply_to_menu(submenu, icons) };
        }
    }
}

unsafe fn menu_item_title(item: id) -> Option<String> {
    // SAFETY: `item` is a live NSMenuItem. Its title is an NSString owned by
    // AppKit and remains alive for the duration of this synchronous traversal.
    let title: id = unsafe { msg_send![item, title] };
    if title == nil {
        return None;
    }
    // SAFETY: NSString.UTF8String is null-terminated and valid while `title`
    // remains alive.
    let bytes: *const c_char = unsafe { msg_send![title, UTF8String] };
    if bytes.is_null() {
        return None;
    }
    Some(unsafe { CStr::from_ptr(bytes) }.to_str().ok()?.to_owned())
}

unsafe fn set_symbol(item: id, symbol: &str, accessibility_description: &str) {
    // SAFETY: NSString initialization accepts valid Rust UTF-8 converted by
    // cocoa-rs, and both temporary objects are balanced with `release`.
    let symbol_name = unsafe { NSString::alloc(nil).init_str(symbol) };
    let description = unsafe { NSString::alloc(nil).init_str(accessibility_description) };
    // SAFETY: imageWithSystemSymbolName:accessibilityDescription: is available
    // on the app's macOS 11+ deployment target.
    let image: id = unsafe {
        msg_send![
            class!(NSImage),
            imageWithSystemSymbolName:symbol_name
            accessibilityDescription:description
        ]
    };
    if image != nil {
        // SAFETY: NSMenuItem accepts an autoreleased NSImage and retains it.
        let _: () = unsafe { msg_send![item, setImage:image] };
    }
    let _: () = unsafe { msg_send![symbol_name, release] };
    let _: () = unsafe { msg_send![description, release] };
}
