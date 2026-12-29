//! Getting the user's attention while they work elsewhere: the Dock badge
//! counts threads waiting for approval; when a turn finishes or needs
//! approval while Agentloft is in the background, the Dock icon bounces
//! and — in the app bundle — a notification banner appears.

/// `count` threads on a computer (an SSH host, or this one) wait for
/// approval: the Dock icon shows how many do on all of them (`0` clears it).
pub fn set_waiting(computer: Option<&str>, count: usize) {
    use std::cell::RefCell;
    use std::collections::HashMap;
    thread_local! {
        static WAITING: RefCell<HashMap<Option<String>, usize>> = RefCell::default();
    }
    let all = WAITING.with(|waiting| {
        let mut waiting = waiting.borrow_mut();
        waiting.insert(computer.map(str::to_owned), count);
        waiting.values().sum()
    });
    platform::set_badge(all);
}

/// Bounce the Dock icon and post a banner, if the app isn't frontmost.
pub fn request(cx: &gpui_kit::App, title: &str, body: &str, id: &str) {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = cx;
        platform::notify(title, body, id);
    }
    #[cfg(not(target_arch = "wasm32"))]
    if cx.active_window().is_none() {
        platform::bounce();
        platform::notify(title, body, id);
    }
}

/// On web, request browser Notification permission once on a user gesture.
pub fn request_browser_permission() {
    #[cfg(target_arch = "wasm32")]
    platform::request_permission();
}

#[cfg(target_os = "macos")]
mod platform {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSRequestUserAttentionType};
    use objc2_foundation::NSString;

    pub fn set_badge(count: usize) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let label = (count > 0).then(|| NSString::from_str(&count.to_string()));
        NSApplication::sharedApplication(mtm)
            .dockTile()
            .setBadgeLabel(label.as_deref());
    }

    pub fn bounce() {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        NSApplication::sharedApplication(mtm)
            .requestUserAttention(NSRequestUserAttentionType::InformationalRequest);
    }

    /// A Notification Center banner. Needs a bundle identifier
    /// (`cargo xtask bundle`); an unbundled dev binary just skips it, since
    /// UNUserNotificationCenter aborts without one.
    pub fn notify(title: &str, body: &str, id: &str) {
        use objc2_foundation::NSBundle;
        use objc2_user_notifications::{
            UNAuthorizationOptions, UNMutableNotificationContent, UNNotificationRequest,
            UNUserNotificationCenter,
        };
        if NSBundle::mainBundle().bundleIdentifier().is_none() {
            return;
        }
        let center = UNUserNotificationCenter::currentNotificationCenter();
        static ASKED: std::sync::Once = std::sync::Once::new();
        ASKED.call_once(|| {
            let done = block2::RcBlock::new(
                |_granted: objc2::runtime::Bool, _err: *mut objc2_foundation::NSError| {},
            );
            center.requestAuthorizationWithOptions_completionHandler(
                UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound,
                &done,
            );
        });
        let content = UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str(title));
        content.setBody(&NSString::from_str(body));
        // One banner per thread: a newer one replaces the older.
        let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
            &NSString::from_str(id),
            &content,
            None,
        );
        center.addNotificationRequest_withCompletionHandler(&request, None);
    }
}

#[cfg(target_arch = "wasm32")]
mod platform {
    use web_sys::{Notification, NotificationOptions, NotificationPermission};

    pub fn set_badge(count: usize) {
        let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
            return;
        };
        if count > 0 {
            doc.set_title(&format!("({count}) Agentloft"));
        } else {
            doc.set_title("Agentloft");
        }
    }

    pub fn request_permission() {
        if Notification::permission() == NotificationPermission::Default {
            let _ = Notification::request_permission();
        }
    }

    pub fn notify(title: &str, body: &str, id: &str) {
        let hidden = web_sys::window()
            .and_then(|w| w.document())
            .is_some_and(|d| d.hidden());
        if !hidden || Notification::permission() != NotificationPermission::Granted {
            return;
        }
        let opts = NotificationOptions::new();
        opts.set_body(body);
        opts.set_tag(id);
        let _ = Notification::new_with_options(title, &opts);
    }
}

#[cfg(all(not(target_os = "macos"), not(target_arch = "wasm32")))]
mod platform {
    pub fn set_badge(_: usize) {}
    pub fn bounce() {}
    pub fn notify(_: &str, _: &str, _: &str) {}
}
