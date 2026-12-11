use std::cell::RefCell;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{DeclaredClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSControlStateValueOff, NSControlStateValueOn, NSEventMask,
    NSEventModifierFlags, NSEventType, NSImage, NSMenu, NSMenuItem, NSScreen, NSStatusBar,
    NSStatusBarButton, NSStatusItem, NSVariableStatusItemLength,
};
use objc2_foundation::{NSNumber, NSObject, NSPoint, NSString};

use crate::config::ActionMode;
use crate::controller::{Phase, UiSnapshot};

/// Screen geometry for anchoring the GPUI popover directly beneath the status bar icon.
#[derive(Debug, Clone, Copy)]
pub struct StatusItemAnchor {
    /// CoreGraphics display ID (`CGDirectDisplayID`) of the screen containing the clicked icon.
    pub cg_display_id: Option<u32>,
    /// Horizontal center of the status bar button in display-local top-down coordinates.
    pub center_x: f32,
    /// Bottom edge of the status bar (menu bar) in display-local top-down coordinates.
    pub bottom_y: f32,
    /// Display width in points.
    pub screen_width: f32,
    /// Display height in points.
    pub screen_height: f32,
}

/// Actions dispatched from the native macOS status bar icon and its right-click context menu.
#[derive(Debug, Clone)]
pub enum StatusBarCommand {
    TogglePopover(Option<StatusItemAnchor>),
    OpenPopover(Option<StatusItemAnchor>),
    ClosePopover,
    ToggleEnabled,
    ToggleLaunchAtLogin,
    SetMode(ActionMode),
    Quit,
}

struct TargetIvars {
    on_command: Box<dyn Fn(StatusBarCommand)>,
    last_snapshot: RefCell<Option<UiSnapshot>>,
    status_item: RefCell<Option<Retained<NSStatusItem>>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = TargetIvars]
    struct AutopauseStatusTarget;

    impl AutopauseStatusTarget {
        #[unsafe(method(onStatusButtonClick:))]
        fn on_status_button_click(&self, _sender: Option<&AnyObject>) {
            let mtm = self.mtm();
            let app = NSApplication::sharedApplication(mtm);
            let is_context_click = app
                .currentEvent()
                .map(|event| {
                    let ty = event.r#type();
                    let flags = event.modifierFlags();
                    ty == NSEventType::RightMouseUp
                        || ty == NSEventType::RightMouseDown
                        || flags.contains(NSEventModifierFlags::Control)
                })
                .unwrap_or(false);

            if is_context_click {
                (self.ivars().on_command)(StatusBarCommand::ClosePopover);
                self.show_context_menu(mtm);
            } else {
                let anchor = self.compute_anchor(mtm);
                (self.ivars().on_command)(StatusBarCommand::TogglePopover(anchor));
            }
        }

        #[unsafe(method(onMenuToggleEnabled:))]
        fn on_menu_toggle_enabled(&self, _sender: Option<&AnyObject>) {
            (self.ivars().on_command)(StatusBarCommand::ToggleEnabled);
        }

        #[unsafe(method(onMenuToggleLogin:))]
        fn on_menu_toggle_login(&self, _sender: Option<&AnyObject>) {
            (self.ivars().on_command)(StatusBarCommand::ToggleLaunchAtLogin);
        }

        #[unsafe(method(onMenuSelectMute:))]
        fn on_menu_select_mute(&self, _sender: Option<&AnyObject>) {
            (self.ivars().on_command)(StatusBarCommand::SetMode(ActionMode::Mute));
        }

        #[unsafe(method(onMenuSelectPause:))]
        fn on_menu_select_pause(&self, _sender: Option<&AnyObject>) {
            (self.ivars().on_command)(StatusBarCommand::SetMode(ActionMode::Pause));
        }

        #[unsafe(method(onMenuOpenControls:))]
        fn on_menu_open_controls(&self, _sender: Option<&AnyObject>) {
            let anchor = self.compute_anchor(self.mtm());
            (self.ivars().on_command)(StatusBarCommand::OpenPopover(anchor));
        }

        #[unsafe(method(onMenuQuit:))]
        fn on_menu_quit(&self, _sender: Option<&AnyObject>) {
            (self.ivars().on_command)(StatusBarCommand::Quit);
        }
    }
);

impl AutopauseStatusTarget {
    fn new(
        mtm: MainThreadMarker,
        on_command: impl Fn(StatusBarCommand) + 'static,
    ) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(TargetIvars {
            on_command: Box::new(on_command),
            last_snapshot: RefCell::new(None),
            status_item: RefCell::new(None),
        });
        unsafe { msg_send![super(this), init] }
    }

    fn compute_anchor(&self, mtm: MainThreadMarker) -> Option<StatusItemAnchor> {
        let item_ref = self.ivars().status_item.borrow();
        let item = item_ref.as_ref()?;
        let button = item.button(mtm)?;
        anchor_for_button(&button, mtm)
    }

    fn show_context_menu(&self, mtm: MainThreadMarker) {
        // Extract button and drop the RefCell borrow BEFORE entering AppKit's nested
        // modal menu run loop (otherwise Quit -> StatusBarIcon::drop panics with BorrowMutError).
        let button = {
            let item_ref = self.ivars().status_item.borrow();
            item_ref.as_ref().and_then(|item| item.button(mtm))
        };
        let Some(button) = button else {
            return;
        };

        let snapshot = self.ivars().last_snapshot.borrow().clone();
        let menu = NSMenu::new(mtm);

        let action_verb = match snapshot.as_ref().map(|s| s.mode).unwrap_or(ActionMode::Mute) {
            ActionMode::Mute => "Muted",
            ActionMode::Pause => "Paused",
        };
        let status_label = match snapshot.as_ref().map(|s| &s.phase) {
            Some(Phase::Disabled) => "Autopause: Off".to_string(),
            Some(Phase::Listening) => "Autopause: Listening".to_string(),
            Some(Phase::Ducking { app_name }) if app_name.is_empty() => {
                format!("{action_verb} for mic")
            }
            Some(Phase::Ducking { app_name }) => format!("{action_verb} for {app_name}"),
            Some(Phase::Restoring { app_name, .. }) if app_name.is_empty() => {
                "Restoring…".to_string()
            }
            Some(Phase::Restoring { app_name, .. }) => format!("Restoring ({app_name})…"),
            None => "Autopause".to_string(),
        };
        let status_item = make_menu_item(mtm, &status_label, None, None);
        status_item.setEnabled(false);
        menu.addItem(&status_item);
        menu.addItem(&NSMenuItem::separatorItem(mtm));

        let enabled = snapshot.as_ref().map(|s| s.enabled).unwrap_or(true);
        let toggle_title = if enabled {
            "Pause Monitoring"
        } else {
            "Enable Monitoring"
        };
        let toggle_item = make_menu_item(
            mtm,
            toggle_title,
            Some(sel!(onMenuToggleEnabled:)),
            Some(self),
        );
        menu.addItem(&toggle_item);

        menu.addItem(&NSMenuItem::separatorItem(mtm));

        let mode = snapshot
            .as_ref()
            .map(|s| s.mode)
            .unwrap_or(ActionMode::Mute);
        let mute_item = make_menu_item(
            mtm,
            "Mode: Mute (Fade Volume)",
            Some(sel!(onMenuSelectMute:)),
            Some(self),
        );
        mute_item.setState(if mode == ActionMode::Mute {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
        menu.addItem(&mute_item);

        let pause_item = make_menu_item(
            mtm,
            "Mode: Pause Playback",
            Some(sel!(onMenuSelectPause:)),
            Some(self),
        );
        pause_item.setState(if mode == ActionMode::Pause {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
        menu.addItem(&pause_item);

        menu.addItem(&NSMenuItem::separatorItem(mtm));

        let open_item = make_menu_item(
            mtm,
            "Open Controls…",
            Some(sel!(onMenuOpenControls:)),
            Some(self),
        );
        menu.addItem(&open_item);

        let login_enabled = snapshot
            .as_ref()
            .map(|s| s.launch_at_login)
            .unwrap_or(false);
        let login_item = make_menu_item(
            mtm,
            "Launch at Login",
            Some(sel!(onMenuToggleLogin:)),
            Some(self),
        );
        login_item.setState(if login_enabled {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
        menu.addItem(&login_item);

        menu.addItem(&NSMenuItem::separatorItem(mtm));

        let quit_item = make_menu_item(mtm, "Quit Autopause", Some(sel!(onMenuQuit:)), Some(self));
        menu.addItem(&quit_item);

        let bounds = button.bounds();
        let location = NSPoint::new(0.0, bounds.size.height + 4.0);
        let _ = menu.popUpMenuPositioningItem_atLocation_inView(None, location, Some(&button));
    }
}

/// Owns the native macOS `NSStatusItem` in the system menu bar.
/// Must be created and updated on the main thread (inside GPUI's App context).
pub struct StatusBarIcon {
    status_item: Retained<NSStatusItem>,
    target: Retained<AutopauseStatusTarget>,
}

impl StatusBarIcon {
    pub fn new(on_command: impl Fn(StatusBarCommand) + 'static) -> Option<Self> {
        let mtm = MainThreadMarker::new()?;
        let bar = NSStatusBar::systemStatusBar();
        let status_item = bar.statusItemWithLength(NSVariableStatusItemLength);
        let target = AutopauseStatusTarget::new(mtm, on_command);
        *target.ivars().status_item.borrow_mut() = Some(status_item.clone());

        if let Some(button) = status_item.button(mtm) {
            // Trigger on mouse-down (matching native macOS menu bar items) so holding a click
            // never outlasts blur-dismissal debounce and bounces the popover back open.
            button.sendActionOn(NSEventMask::LeftMouseDown | NSEventMask::RightMouseDown);
            unsafe {
                button.setTarget(Some(&target));
                button.setAction(Some(sel!(onStatusButtonClick:)));
            }
            apply_button_icon(&button, &Phase::Listening);
        }

        Some(Self {
            status_item,
            target,
        })
    }

    pub fn update(&self, snapshot: &UiSnapshot) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        *self.target.ivars().last_snapshot.borrow_mut() = Some(snapshot.clone());
        if let Some(button) = self.status_item.button(mtm) {
            apply_button_icon(&button, &snapshot.phase);
            let action_verb = match snapshot.mode {
                ActionMode::Mute => "Muted",
                ActionMode::Pause => "Paused",
            };
            let tooltip = match &snapshot.phase {
                Phase::Disabled => "Autopause — Off".to_string(),
                Phase::Listening => "Autopause — Listening".to_string(),
                Phase::Ducking { app_name } if app_name.is_empty() => {
                    format!("Autopause — {action_verb} for mic")
                }
                Phase::Ducking { app_name } => format!("Autopause — {action_verb} for {app_name}"),
                Phase::Restoring {
                    app_name,
                    remaining_ms,
                } => {
                    let secs = (*remaining_ms as f32) / 1000.0;
                    if app_name.is_empty() {
                        format!("Autopause — Restoring in {secs:.1}s")
                    } else {
                        format!("Autopause — Restoring in {secs:.1}s ({app_name})")
                    }
                }
            };
            button.setToolTip(Some(&NSString::from_str(&tooltip)));
        }
    }

    pub fn current_anchor(&self) -> Option<StatusItemAnchor> {
        let mtm = MainThreadMarker::new()?;
        let button = self.status_item.button(mtm)?;
        anchor_for_button(&button, mtm)
    }
}

impl Drop for StatusBarIcon {
    fn drop(&mut self) {
        if let Some(mtm) = MainThreadMarker::new() {
            if let Some(button) = self.status_item.button(mtm) {
                unsafe {
                    button.setTarget(None);
                    button.setAction(None);
                }
            }
        }
        *self.target.ivars().status_item.borrow_mut() = None;
        let bar = NSStatusBar::systemStatusBar();
        bar.removeStatusItem(&self.status_item);
    }
}

fn apply_button_icon(button: &NSStatusBarButton, phase: &Phase) {
    let (symbol_name, desc, dimmed) = match phase {
        Phase::Disabled => ("mic", "Autopause Off", true),
        Phase::Listening => ("mic.fill", "Autopause Listening", false),
        Phase::Ducking { .. } | Phase::Restoring { .. } => {
            ("mic.slash.fill", "Autopause Ducking", false)
        }
    };

    let ns_name = NSString::from_str(symbol_name);
    let ns_desc = NSString::from_str(desc);
    if let Some(image) =
        NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns_name, Some(&ns_desc))
    {
        image.setTemplate(true);
        button.setImage(Some(&image));
        button.setTitle(&NSString::from_str(""));
    } else {
        // Fallback glyph if SF Symbols ever fails to resolve.
        let glyph = if phase.is_ducked() { "●" } else { "○" };
        button.setTitle(&NSString::from_str(glyph));
    }
    button.setAppearsDisabled(dimmed);
}

fn make_menu_item(
    mtm: MainThreadMarker,
    title: &str,
    action: Option<objc2::runtime::Sel>,
    target: Option<&AutopauseStatusTarget>,
) -> Retained<NSMenuItem> {
    let ns_title = NSString::from_str(title);
    let empty_key = NSString::from_str("");
    let item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &ns_title,
            action,
            &empty_key,
        )
    };
    if let Some(target) = target {
        unsafe {
            item.setTarget(Some(target));
        }
    }
    item
}

fn anchor_for_button(
    button: &NSStatusBarButton,
    mtm: MainThreadMarker,
) -> Option<StatusItemAnchor> {
    let window = button.window()?;
    let button_frame = window.frame();
    let screen = window
        .screen()
        .or_else(|| NSScreen::mainScreen(mtm))
        .or_else(|| NSScreen::screens(mtm).firstObject())?;
    let screen_frame = screen.frame();

    // Extract CGDirectDisplayID from screen.deviceDescription()["NSScreenNumber"].
    let cg_display_id = {
        let desc = screen.deviceDescription();
        let key = NSString::from_str("NSScreenNumber");
        desc.objectForKey(&key).and_then(|obj| {
            obj.downcast::<NSNumber>()
                .ok()
                .map(|num| num.unsignedIntValue())
        })
    };

    // Convert AppKit bottom-left coordinates into GPUI display-local top-down coordinates.
    let center_x =
        ((button_frame.origin.x + button_frame.size.width * 0.5) - screen_frame.origin.x) as f32;
    let screen_top = screen_frame.origin.y + screen_frame.size.height;
    let bottom_y = (screen_top - button_frame.origin.y).max(24.0) as f32;

    Some(StatusItemAnchor {
        cg_display_id,
        center_x,
        bottom_y,
        screen_width: screen_frame.size.width as f32,
        screen_height: screen_frame.size.height as f32,
    })
}
