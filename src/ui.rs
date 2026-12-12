use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::base::{Spring, spring};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::theme::{Theme, ThemeMode};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::config::{ActionMode, AppConfig, AppFilterMode, KnownApp};
use crate::controller::{AutopauseService, Phase, UiSnapshot};
use crate::window_anchor::{apply_rounded_window_clip, set_content_height_pinned_top};

pub const POPOVER_WIDTH: f32 = 320.0;

const PANEL_PADDING_X: f32 = 16.0;
const LABEL_COLUMN: f32 = 96.0;
const VALUE_COLUMN: f32 = 52.0;
const ROW_HEIGHT: f32 = 28.0;
const ROW_GAP: f32 = 4.0;
const APP_ROW_HEIGHT: f32 = 26.0;
const MAX_APP_ROWS: usize = 6;

/// The level strip: 38 segments of 5 px with 2 px gaps fill the 264 px inside the well.
const SEGMENTS: usize = 38;
const SEGMENT_WIDTH: f32 = 5.0;
const SEGMENT_GAP: f32 = 2.0;
const SEGMENT_HEIGHT: f32 = 18.0;

/// How fast the level strip follows the output volume. Critically damped: the
/// strip settles like a meter needle and does not overshoot.
const METER_BALLISTICS: Spring = Spring::new(Duration::from_millis(160));

pub type AppCallback = Arc<dyn Fn(&mut App) + Send + Sync>;
pub type WindowCloseCallback = Arc<dyn Fn(AnyWindowHandle, &mut App) + Send + Sync>;

/// Where the popover sends the user's changes.
pub enum PopoverBackend {
    /// The running audio service. It applies the change and sends a new snapshot back.
    Service(Arc<AutopauseService>),
    /// `--demo`: changes stay inside the popover. No sound and no saved setting changes.
    Demo,
}

pub struct PopoverConfig {
    pub backend: PopoverBackend,
    pub snapshot: UiSnapshot,
    /// The output volume before the current duck, when the caller knows it.
    pub held_volume_pct: Option<u8>,
    /// Switch between the light and dark palette together with macOS.
    pub follow_system_appearance: bool,
    pub on_quit: AppCallback,
    /// Called after the popover closed because it lost focus. `None` keeps it open.
    pub on_blur_dismiss: Option<WindowCloseCallback>,
    pub on_escape_close: WindowCloseCallback,
}

/// A first guess of the popover height for the window that is about to open.
/// It errs on the tall side: the transparent window shows nothing below the
/// panel, and the first frame sets the measured height.
pub fn estimated_popover_height(snapshot: &UiSnapshot) -> f32 {
    let mut height: f32 = 232.0;
    if snapshot.mode == ActionMode::Mute {
        height += ROW_HEIGHT + ROW_GAP;
    }
    let show_trigger =
        snapshot.per_process_supported || snapshot.app_filter == AppFilterMode::OnlySelected;
    if show_trigger {
        height += ROW_HEIGHT + ROW_GAP;
        if snapshot.app_filter == AppFilterMode::OnlySelected {
            let rows = if snapshot.per_process_supported {
                visible_apps(snapshot).len().clamp(2, MAX_APP_ROWS) as f32
            } else {
                2.5
            };
            height += 8.0 + rows * APP_ROW_HEIGHT;
        }
    }
    height
}

/// The colors of the popover for one appearance.
///
/// Neutrals carry a slight petrol tint. One hue per state: teal while sound
/// passes, amber while a microphone holds it down, yellow-green while it waits to
/// return, grey when Autopause is off.
#[derive(Clone, Copy)]
pub struct Palette {
    panel_top: Hsla,
    panel_bottom: Hsla,
    panel_edge: Hsla,
    well: Hsla,
    well_edge: Hsla,
    well_shade: Hsla,
    raised: Hsla,
    hairline: Hsla,
    ink: Hsla,
    ink_muted: Hsla,
    ink_faint: Hsla,
    segment_idle: Hsla,
    track: Hsla,
    thumb: Hsla,
    listening: Hsla,
    ducking: Hsla,
    restoring: Hsla,
    off: Hsla,
}

fn hex(value: u32) -> Hsla {
    rgb(value).into()
}

impl Palette {
    fn dark() -> Self {
        Self {
            panel_top: hex(0x222B2D),
            panel_bottom: hex(0x1C2426),
            panel_edge: hex(0x3A4649),
            well: hex(0x141A1C),
            well_edge: hex(0x2A3436),
            well_shade: black().opacity(0.35),
            raised: hex(0x3A474A),
            hairline: hex(0x303B3E),
            ink: hex(0xEAF1F0),
            ink_muted: hex(0x9AAAA9),
            ink_faint: hex(0x5F6E6D),
            segment_idle: hex(0x232C2E),
            track: hex(0x3A4649),
            thumb: hex(0xF2F6F5),
            listening: hex(0x45D3C2),
            ducking: hex(0xF3AB3F),
            restoring: hex(0xC9DA52),
            off: hex(0x6C7B7A),
        }
    }

    fn light() -> Self {
        Self {
            panel_top: hex(0xF7F9F9),
            panel_bottom: hex(0xF1F5F4),
            panel_edge: hex(0xC3CDCC),
            well: hex(0xE2E9E8),
            well_edge: hex(0xD3DCDB),
            well_shade: hex(0x152122).opacity(0.10),
            raised: hex(0xFFFFFF),
            hairline: hex(0xD5DDDC),
            ink: hex(0x152122),
            ink_muted: hex(0x586969),
            ink_faint: hex(0x93A19F),
            segment_idle: hex(0xD2DBDA),
            track: hex(0xCAD4D3),
            thumb: hex(0xFFFFFF),
            listening: hex(0x0F9E90),
            ducking: hex(0xD98A0B),
            restoring: hex(0x86A315),
            off: hex(0x93A19F),
        }
    }

    fn for_appearance(dark: bool) -> Self {
        if dark { Self::dark() } else { Self::light() }
    }

    fn current(cx: &App) -> Self {
        Self::for_appearance(cx.theme().mode.is_dark())
    }

    fn phase_color(&self, phase: &Phase) -> Hsla {
        match phase {
            Phase::Disabled => self.off,
            Phase::Listening => self.listening,
            Phase::Ducking { .. } => self.ducking,
            Phase::Restoring { .. } => self.restoring,
        }
    }
}

/// Selects the light or dark GPUI Kit theme and puts the Autopause palette on its controls.
pub fn apply_theme(mode: ThemeMode, cx: &mut App) {
    let dark = mode.is_dark();
    if cx.theme().mode.is_dark() != dark {
        Theme::change(mode, None, cx);
    }
    let palette = Palette::for_appearance(dark);
    Theme::update(cx, |theme| {
        theme.radius = px(6.0);
        theme.radius_lg = px(8.0);

        let colors = &mut theme.colors;
        colors.foreground = palette.ink;
        colors.muted = palette.well;
        colors.muted_foreground = palette.ink_muted;
        colors.border = palette.hairline;
        colors.input = palette.ink_faint;
        colors.ring = palette.listening;
        colors.popover = palette.panel_top;
        colors.popover_foreground = palette.ink;

        // Sliders and checkboxes use the ink color. Only the state shows a hue.
        colors.primary = palette.ink;
        colors.primary_hover = palette.ink;
        colors.primary_active = palette.ink;
        colors.primary_foreground = palette.panel_top;
        colors.slider_bar = palette.ink;
        colors.slider_thumb = palette.thumb;
        colors.switch = palette.track;
        colors.switch_thumb = palette.thumb;

        colors.secondary = palette.well;
        colors.secondary_hover = palette.well;
        colors.secondary_active = palette.well_edge;
        colors.secondary_foreground = palette.ink;
        colors.accent = palette.well;
        colors.accent_foreground = palette.ink;

        // The segmented control paints its selected pill with `background`.
        colors.background = palette.raised;
        colors.tab_bar_segmented = palette.well;
        colors.tab_foreground = palette.ink_muted;
        colors.tab_active_foreground = palette.ink;
    });
}

/// Applies the Autopause theme that matches a macOS window appearance.
pub fn sync_theme_to_appearance(appearance: WindowAppearance, cx: &mut App) {
    let mode = match appearance {
        WindowAppearance::Dark | WindowAppearance::VibrantDark => ThemeMode::Dark,
        WindowAppearance::Light | WindowAppearance::VibrantLight => ThemeMode::Light,
    };
    apply_theme(mode, cx);
}

/// The header line: the state in the user's words.
fn status_title(snapshot: &UiSnapshot) -> String {
    let action = match snapshot.mode {
        ActionMode::Mute => "Muted",
        ActionMode::Pause => "Paused",
    };
    match &snapshot.phase {
        Phase::Disabled => "Off".to_string(),
        Phase::Listening => "Listening".to_string(),
        Phase::Ducking { app_name } if app_name.is_empty() => format!("{action} for mic"),
        Phase::Ducking { app_name } => format!("{action} for {app_name}"),
        Phase::Restoring { remaining_ms, .. } => {
            format!("Restoring in {:.1} s", (*remaining_ms as f32) / 1000.0)
        }
    }
}

fn fade_label(fade_ms: u32) -> String {
    if fade_ms == 0 {
        "Instant".to_string()
    } else {
        format!("{fade_ms} ms")
    }
}

fn restore_delay_label(delay_ms: u32) -> String {
    if delay_ms == 0 {
        "Instant".to_string()
    } else {
        format!("{:.1} s", (delay_ms as f32) / 1000.0)
    }
}

/// What the level strip shows, as fractions of full volume.
#[derive(Debug, Clone, Copy, PartialEq)]
struct StripLevels {
    /// Sound that plays now: the lit segments.
    lit: f32,
    /// The level the sound returns to. Segments between `lit` and `hold` show
    /// how much Autopause holds back.
    hold: f32,
}

fn strip_levels(snapshot: &UiSnapshot, held_volume_pct: Option<u8>) -> StripLevels {
    let fraction = |pct: u8| (f32::from(pct) / 100.0).clamp(0.0, 1.0);
    let Some(volume) = snapshot.output_volume_pct.map(fraction) else {
        return StripLevels {
            lit: 0.0,
            hold: 0.0,
        };
    };
    if !snapshot.phase.is_ducked() {
        return StripLevels {
            lit: volume,
            hold: volume,
        };
    }
    match snapshot.mode {
        // The volume itself falls. The held level is where it started.
        ActionMode::Mute => StripLevels {
            lit: volume,
            hold: held_volume_pct.map(fraction).unwrap_or(volume).max(volume),
        },
        // The volume stays, but the players are paused: nothing sounds.
        ActionMode::Pause => StripLevels {
            lit: 0.0,
            hold: volume,
        },
    }
}

fn lit_segments(fraction: f32) -> usize {
    let segments = (fraction.clamp(0.0, 1.0) * SEGMENTS as f32).round() as usize;
    // A volume above zero always lights one segment.
    if fraction > 0.0 { segments.max(1) } else { 0 }
}

/// All apps shown in the "Only selected" picker, ordered with selected and currently-active
/// apps first (most recent first), followed by remaining remembered apps (most recent first).
///
/// Selected apps are NEVER omitted; when more than `MAX_APP_ROWS` apps exist, the picker scrolls.
fn visible_apps(snapshot: &UiSnapshot) -> Vec<KnownApp> {
    let mut pinned = Vec::new();
    let mut others = Vec::new();

    for app in snapshot.known_apps.iter().rev() {
        let is_selected = snapshot.selected_bundle_ids.contains(&app.bundle_id);
        let live = is_live(snapshot, &app.bundle_id);
        if is_selected || live {
            pinned.push(app.clone());
        } else {
            others.push(app.clone());
        }
    }

    // Defensive: ensure every selected bundle ID is reachable even if missing from `known_apps`.
    for bundle_id in &snapshot.selected_bundle_ids {
        if !pinned.iter().any(|app| &app.bundle_id == bundle_id) {
            pinned.push(KnownApp {
                bundle_id: bundle_id.clone(),
                display_name: bundle_id
                    .rsplit('.')
                    .next()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(bundle_id)
                    .to_string(),
            });
        }
    }

    pinned.extend(others);
    pinned
}

fn is_live(snapshot: &UiSnapshot, bundle_id: &str) -> bool {
    snapshot
        .active_mic_apps
        .iter()
        .any(|live| live.bundle_id == bundle_id)
}

/// Digits of equal width, so a value that counts does not shift its neighbors.
fn tabular_figures() -> FontFeatures {
    FontFeatures(Arc::new(vec![("tnum".to_string(), 1)]))
}

/// A settings row: the label in the left column, the control added by the caller.
fn setting_row(label: &'static str, palette: Palette) -> Div {
    h_flex().w_full().h(px(ROW_HEIGHT)).items_center().child(
        div()
            .flex_none()
            .w(px(LABEL_COLUMN))
            .text_color(palette.ink_muted)
            .child(label),
    )
}

/// Makes the window as tall as the panel. Runs in prepaint with the panel's bounds.
fn fit_window_to_panel(
    panel: Bounds<Pixels>,
    requested_height: &Cell<f32>,
    window: &mut Window,
    cx: &mut App,
) {
    let wanted = panel.size.height.as_f32().ceil();
    let current = window.viewport_size().height.as_f32();
    if (wanted - current).abs() < 0.5 {
        return;
    }
    // One request per height: the frame change lands a moment later, and a
    // height that AppKit refuses must not be requested again on every frame.
    if (requested_height.get() - wanted).abs() < 0.5 {
        return;
    }
    requested_height.set(wanted);
    set_content_height_pinned_top(window, wanted, cx);
}

pub struct AutopausePopover {
    backend: PopoverBackend,
    snapshot: UiSnapshot,
    held_volume_pct: Option<u8>,
    fade_slider: Entity<SliderState>,
    restore_slider: Entity<SliderState>,
    fade_dragging: bool,
    restore_dragging: bool,
    on_quit: AppCallback,
    on_escape_close: WindowCloseCallback,
    requested_height: Rc<Cell<f32>>,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl AutopausePopover {
    pub fn new(config: PopoverConfig, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let PopoverConfig {
            backend,
            snapshot,
            held_volume_pct,
            follow_system_appearance,
            on_quit,
            on_blur_dismiss,
            on_escape_close,
        } = config;

        let fade_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(AppConfig::MAX_FADE_MS as f32)
                .step(10.0)
                .default_value(snapshot.fade_ms as f32)
        });

        let restore_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(AppConfig::MAX_RESTORE_DELAY_MS as f32)
                .step(100.0)
                .default_value(snapshot.restore_delay_ms as f32)
        });

        let mut subscriptions = vec![
            cx.subscribe(&fade_slider, |this, _, event: &SliderEvent, cx| {
                let (value, persist) = match event {
                    SliderEvent::Change(v) => {
                        this.fade_dragging = true;
                        (v.end().round() as u32, false)
                    }
                    SliderEvent::Release(v) => {
                        this.fade_dragging = false;
                        (v.end().round() as u32, true)
                    }
                };
                if this.snapshot.fade_ms != value || persist {
                    this.snapshot.fade_ms = value;
                    if let PopoverBackend::Service(service) = &this.backend {
                        service.set_fade_ms(value, persist);
                    }
                    cx.notify();
                }
            }),
            cx.subscribe(&restore_slider, |this, _, event: &SliderEvent, cx| {
                let (value, persist) = match event {
                    SliderEvent::Change(v) => {
                        this.restore_dragging = true;
                        (v.end().round() as u32, false)
                    }
                    SliderEvent::Release(v) => {
                        this.restore_dragging = false;
                        (v.end().round() as u32, true)
                    }
                };
                if this.snapshot.restore_delay_ms != value || persist {
                    this.snapshot.restore_delay_ms = value;
                    if let PopoverBackend::Service(service) = &this.backend {
                        service.set_restore_delay_ms(value, persist);
                    }
                    cx.notify();
                }
            }),
        ];

        // Close when the user clicks outside the popover, flushing any in-progress slider drag.
        if let Some(on_blur_dismiss) = on_blur_dismiss {
            subscriptions.push(
                cx.observe_window_activation(window, move |this, window, cx| {
                    if !window.is_window_active() {
                        this.commit_pending_sliders();
                        let closing = window.window_handle();
                        window.remove_window();
                        on_blur_dismiss(closing, cx);
                    }
                }),
            );
        }

        if follow_system_appearance {
            subscriptions.push(cx.observe_window_appearance(window, |_this, window, cx| {
                sync_theme_to_appearance(window.appearance(), cx);
            }));
        }

        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);
        apply_rounded_window_clip(window);

        let initial_held = snapshot.held_volume_pct.or(held_volume_pct);
        let mut this = Self {
            backend,
            snapshot,
            held_volume_pct: initial_held,
            fade_slider,
            restore_slider,
            fade_dragging: false,
            restore_dragging: false,
            on_quit,
            on_escape_close,
            requested_height: Rc::new(Cell::new(0.0)),
            focus_handle,
            _subscriptions: subscriptions,
        };
        this.track_held_volume();
        this
    }

    /// Applies an updated service snapshot. The window follows the new layout on the next frame.
    pub fn apply_snapshot(
        &mut self,
        snapshot: UiSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if snapshot.seq > 0 && snapshot.seq < self.snapshot.seq {
            return;
        }
        if !self.fade_dragging && self.snapshot.fade_ms != snapshot.fade_ms {
            let value = snapshot.fade_ms as f32;
            self.fade_slider.update(cx, |slider, cx| {
                slider.set_value(value, window, cx);
            });
        }
        if !self.restore_dragging && self.snapshot.restore_delay_ms != snapshot.restore_delay_ms {
            let value = snapshot.restore_delay_ms as f32;
            self.restore_slider.update(cx, |slider, cx| {
                slider.set_value(value, window, cx);
            });
        }

        let preserve_fade = if self.fade_dragging {
            Some(self.snapshot.fade_ms)
        } else {
            None
        };
        let preserve_restore = if self.restore_dragging {
            Some(self.snapshot.restore_delay_ms)
        } else {
            None
        };

        self.snapshot = snapshot;
        if let Some(fade_ms) = preserve_fade {
            self.snapshot.fade_ms = fade_ms;
        }
        if let Some(delay_ms) = preserve_restore {
            self.snapshot.restore_delay_ms = delay_ms;
        }
        self.track_held_volume();
        cx.notify();
    }

    /// Flushes any debounced slider changes immediately when the popover closes mid-drag.
    fn commit_pending_sliders(&mut self) {
        if self.fade_dragging || self.restore_dragging {
            self.fade_dragging = false;
            self.restore_dragging = false;
            if let PopoverBackend::Service(service) = &self.backend {
                service.flush_config();
            }
        }
    }

    /// Uses the service's authoritative pre-duck volume when available, and remembers the
    /// live idle volume while listening so Pause mode also knows the held level.
    fn track_held_volume(&mut self) {
        if let Some(held) = self.snapshot.held_volume_pct {
            self.held_volume_pct = Some(held);
        } else if !self.snapshot.phase.is_ducked() {
            self.held_volume_pct = self.snapshot.output_volume_pct;
        }
    }

    fn set_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        match &self.backend {
            PopoverBackend::Service(service) => service.set_enabled(enabled),
            PopoverBackend::Demo => {
                self.snapshot.enabled = enabled;
                self.snapshot.phase = if enabled {
                    Phase::Listening
                } else {
                    Phase::Disabled
                };
                cx.notify();
            }
        }
    }

    fn set_mode(&mut self, mode: ActionMode, cx: &mut Context<Self>) {
        match &self.backend {
            PopoverBackend::Service(service) => service.set_mode(mode),
            PopoverBackend::Demo => {
                self.snapshot.mode = mode;
                cx.notify();
            }
        }
    }

    fn set_app_filter(&mut self, filter: AppFilterMode, cx: &mut Context<Self>) {
        match &self.backend {
            PopoverBackend::Service(service) => service.set_app_filter(filter),
            PopoverBackend::Demo => {
                self.snapshot.app_filter = filter;
                cx.notify();
            }
        }
    }

    fn toggle_selected_app(&mut self, bundle_id: &str, cx: &mut Context<Self>) {
        match &self.backend {
            PopoverBackend::Service(service) => service.toggle_selected_app(bundle_id),
            PopoverBackend::Demo => {
                if !self.snapshot.selected_bundle_ids.remove(bundle_id) {
                    self.snapshot
                        .selected_bundle_ids
                        .insert(bundle_id.to_string());
                }
                cx.notify();
            }
        }
    }

    fn set_launch_at_login(&mut self, enabled: bool, cx: &mut Context<Self>) {
        match &self.backend {
            PopoverBackend::Service(service) => service.set_launch_at_login(enabled),
            PopoverBackend::Demo => {
                self.snapshot.launch_at_login = enabled;
                cx.notify();
            }
        }
    }

    fn render_header(&self, palette: Palette, cx: &mut Context<Self>) -> AnyElement {
        let tone = palette.phase_color(&self.snapshot.phase);
        let off = self.snapshot.phase == Phase::Disabled;

        // A lit lamp with a soft halo, or an empty ring when Autopause is off.
        let lamp = div()
            .flex_none()
            .size(px(14.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .when(!off, |lamp| lamp.bg(tone.opacity(0.2)))
            .child(
                div()
                    .size(px(8.0))
                    .rounded_full()
                    .when(off, |dot| dot.border_1().border_color(tone))
                    .when(!off, |dot| dot.bg(tone)),
            );

        h_flex()
            .w_full()
            .h(px(24.0))
            .items_center()
            .gap(px(8.0))
            .child(lamp)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(14.0))
                    .font_semibold()
                    .child(status_title(&self.snapshot)),
            )
            .child(
                Switch::new("master-enabled")
                    .checked(self.snapshot.enabled)
                    .color(palette.listening)
                    .accessibility_label("Autopause")
                    .on_click(cx.listener(|this, checked: &bool, _window, cx| {
                        this.set_enabled(*checked, cx);
                    })),
            )
            .into_any_element()
    }

    /// The output level as a row of meter segments, with the device and the
    /// volume below it. Lit segments are sound that plays now. Dim segments in
    /// the state color are sound that Autopause holds back and returns later.
    fn render_level_strip(
        &self,
        palette: Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let levels = strip_levels(&self.snapshot, self.held_volume_pct);
        let lit_fraction = spring("autopause-level", levels.lit, METER_BALLISTICS, window, cx);
        let lit = lit_segments(lit_fraction);
        let hold = lit_segments(levels.hold).max(lit);

        let tone = palette.phase_color(&self.snapshot.phase);
        let held_back = tone.opacity(0.3);

        let segments = (0..SEGMENTS).map(|ix| {
            let fill = if ix < lit {
                tone
            } else if ix < hold {
                held_back
            } else {
                palette.segment_idle
            };
            div()
                .flex_none()
                .w(px(SEGMENT_WIDTH))
                .h(px(SEGMENT_HEIGHT))
                .rounded(px(1.5))
                .bg(fill)
        });

        let well = h_flex()
            .w_full()
            .h(px(30.0))
            .px(px(11.0))
            .gap(px(SEGMENT_GAP))
            .items_center()
            .rounded(px(7.0))
            .bg(palette.well)
            .border_1()
            .border_color(palette.well_edge)
            .shadow(vec![
                BoxShadow::new(px(0.0), px(1.0), palette.well_shade)
                    .blur_radius(px(2.0))
                    .inset(),
            ])
            .children(segments);

        let legend = h_flex()
            .w_full()
            .px(px(1.0))
            .gap(px(8.0))
            .items_center()
            .justify_between()
            .text_size(px(11.0))
            .line_height(px(14.0))
            .text_color(palette.ink_muted)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(self.snapshot.output_device_name.clone()),
            )
            .when_some(self.snapshot.output_volume_pct, |legend, pct| {
                legend.child(
                    div()
                        .flex_none()
                        .font_features(tabular_figures())
                        .child(format!("{pct}%")),
                )
            });

        v_flex()
            .w_full()
            .mt(px(12.0))
            .gap(px(6.0))
            .child(well)
            .child(legend)
            .into_any_element()
    }

    fn render_mode_row(&self, palette: Palette, cx: &mut Context<Self>) -> AnyElement {
        let selected_index = match self.snapshot.mode {
            ActionMode::Mute => 0,
            ActionMode::Pause => 1,
        };

        setting_row("Mode", palette)
            .child(
                div().flex_1().min_w_0().child(
                    TabBar::new("action-mode-tabs")
                        .segmented()
                        .small()
                        .w_full()
                        .selected_index(selected_index)
                        .on_click(cx.listener(|this, index: &usize, _window, cx| {
                            let mode = if *index == 0 {
                                ActionMode::Mute
                            } else {
                                ActionMode::Pause
                            };
                            this.set_mode(mode, cx);
                        }))
                        .child(Tab::new().label("Mute").flex_1())
                        .child(Tab::new().label("Pause").flex_1()),
                ),
            )
            .into_any_element()
    }

    fn render_slider_row(
        label: &'static str,
        slider: &Entity<SliderState>,
        value: String,
        palette: Palette,
    ) -> AnyElement {
        setting_row(label, palette)
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Slider::new(slider).accessibility_label(label)),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w(px(VALUE_COLUMN))
                            .text_right()
                            .font_features(tabular_figures())
                            .child(value),
                    ),
            )
            .into_any_element()
    }

    fn render_trigger_row(&self, palette: Palette, cx: &mut Context<Self>) -> AnyElement {
        let selected_index = match self.snapshot.app_filter {
            AppFilterMode::AnyApp => 0,
            AppFilterMode::OnlySelected => 1,
        };

        setting_row("Trigger", palette)
            .child(
                div().flex_1().min_w_0().child(
                    TabBar::new("app-filter-tabs")
                        .segmented()
                        .small()
                        .w_full()
                        .selected_index(selected_index)
                        .on_click(cx.listener(|this, index: &usize, _window, cx| {
                            let filter = if *index == 0 {
                                AppFilterMode::AnyApp
                            } else {
                                AppFilterMode::OnlySelected
                            };
                            this.set_app_filter(filter, cx);
                        }))
                        .child(Tab::new().label("Any app").flex_1())
                        .child(Tab::new().label("Only selected").flex_1()),
                ),
            )
            .into_any_element()
    }

    /// The apps that may trigger Autopause, under the control column.
    fn render_app_list(&self, palette: Palette, cx: &mut Context<Self>) -> AnyElement {
        let list = v_flex().w_full().pl(px(LABEL_COLUMN)).pt(px(2.0));

        if !self.snapshot.per_process_supported {
            return list
                .child(
                    div()
                        .py(px(4.0))
                        .text_size(px(12.0))
                        .line_height(px(16.0))
                        .text_color(palette.ink_muted)
                        .child(
                            "Per-app filtering is unavailable without macOS 14.2+ process info. Switch to Any app to monitor microphones.",
                        ),
                )
                .into_any_element();
        }

        let apps = visible_apps(&self.snapshot);
        if apps.is_empty() {
            return list
                .child(
                    div()
                        .py(px(4.0))
                        .text_size(px(12.0))
                        .line_height(px(16.0))
                        .text_color(palette.ink_muted)
                        .child("Apps appear here after they use the microphone."),
                )
                .into_any_element();
        }

        let needs_scroll = apps.len() > MAX_APP_ROWS;
        let rows: Vec<AnyElement> = apps
            .into_iter()
            .map(|app| {
                let bundle_id = app.bundle_id.clone();
                let checked = self.snapshot.selected_bundle_ids.contains(&bundle_id);
                let live = is_live(&self.snapshot, &bundle_id);

                h_flex()
                    .w_full()
                    .h(px(APP_ROW_HEIGHT))
                    .pl(px(2.0))
                    .gap(px(8.0))
                    .items_center()
                    .child(
                        div().flex_1().min_w_0().child(
                            Checkbox::new(SharedString::from(format!("app-check-{bundle_id}")))
                                .label(app.display_name.clone())
                                .checked(checked)
                                .small()
                                .text_size(px(13.0))
                                .on_click(cx.listener(
                                    move |this, _checked: &bool, _window, cx| {
                                        this.toggle_selected_app(&bundle_id, cx);
                                    },
                                )),
                        ),
                    )
                    // Amber dot: this app uses the microphone now.
                    .when(live, |row| {
                        row.child(
                            div()
                                .flex_none()
                                .mr(px(2.0))
                                .size(px(6.0))
                                .rounded_full()
                                .bg(palette.ducking),
                        )
                    })
                    .into_any_element()
            })
            .collect();

        if needs_scroll {
            list.child(
                v_flex()
                    .id("autopause-app-list-scroll")
                    .w_full()
                    .max_h(px(MAX_APP_ROWS as f32 * APP_ROW_HEIGHT))
                    .pr(px(6.0))
                    .children(rows)
                    .overflow_y_scrollbar(),
            )
            .into_any_element()
        } else {
            list.children(rows).into_any_element()
        }
    }

    fn render_footer(&self, palette: Palette, cx: &mut Context<Self>) -> AnyElement {
        h_flex()
            .w_full()
            .mt(px(10.0))
            .pt(px(8.0))
            .border_t_1()
            .border_color(palette.hairline)
            .items_center()
            .justify_between()
            .child(
                h_flex()
                    .items_center()
                    .gap(px(8.0))
                    .text_color(palette.ink_muted)
                    .child(
                        Switch::new("launch-at-login")
                            .checked(self.snapshot.launch_at_login)
                            .small()
                            .color(palette.ink_muted)
                            .accessibility_label("Launch at login")
                            .on_click(cx.listener(|this, checked: &bool, _window, cx| {
                                this.set_launch_at_login(*checked, cx);
                            })),
                    )
                    .child("Launch at login"),
            )
            .child(
                Button::new("quit-btn")
                    .ghost()
                    .small()
                    .label("Quit")
                    .on_click(cx.listener(|this, _event: &ClickEvent, _window, cx| {
                        let on_quit = Arc::clone(&this.on_quit);
                        on_quit(cx);
                    })),
            )
            .into_any_element()
    }
}

impl Render for AutopausePopover {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = Palette::current(cx);
        let on_escape_close = Arc::clone(&self.on_escape_close);
        let requested_height = Rc::clone(&self.requested_height);

        let show_fade = self.snapshot.mode == ActionMode::Mute;
        let show_trigger = self.snapshot.per_process_supported
            || self.snapshot.app_filter == AppFilterMode::OnlySelected;
        let show_apps = self.snapshot.app_filter == AppFilterMode::OnlySelected;

        let controls = v_flex()
            .w_full()
            .mt(px(14.0))
            .gap(px(ROW_GAP))
            .child(self.render_mode_row(palette, cx))
            .when(show_fade, |controls| {
                controls.child(Self::render_slider_row(
                    "Fade",
                    &self.fade_slider,
                    fade_label(self.snapshot.fade_ms),
                    palette,
                ))
            })
            .child(Self::render_slider_row(
                "Restore delay",
                &self.restore_slider,
                restore_delay_label(self.snapshot.restore_delay_ms),
                palette,
            ))
            .when(show_trigger, |controls| {
                controls.child(self.render_trigger_row(palette, cx))
            })
            .when(show_apps, |controls| {
                controls.child(self.render_app_list(palette, cx))
            });

        // The panel takes the height of its content. The window follows it and
        // keeps its top edge under the menu bar.
        v_flex()
            .id("autopause-popover")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    this.commit_pending_sliders();
                    let closing = window.window_handle();
                    window.remove_window();
                    on_escape_close(closing, cx);
                }
            }))
            .relative()
            .w_full()
            .px(px(PANEL_PADDING_X))
            .pt(px(14.0))
            .pb(px(10.0))
            .rounded(px(12.0))
            .border_1()
            .border_color(palette.panel_edge)
            .bg(linear_gradient(
                180.0,
                linear_color_stop(palette.panel_top, 0.0),
                linear_color_stop(palette.panel_bottom, 1.0),
            ))
            .text_size(px(13.0))
            .text_color(palette.ink)
            .child(self.render_header(palette, cx))
            .child(self.render_level_strip(palette, window, cx))
            .child(controls)
            .child(self.render_footer(palette, cx))
            .child(
                canvas(
                    move |bounds, window, cx| {
                        fit_window_to_panel(bounds, &requested_height, window, cx);
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{
        MAX_APP_ROWS, SEGMENTS, StripLevels, estimated_popover_height, fade_label, lit_segments,
        restore_delay_label, status_title, strip_levels, visible_apps,
    };
    use crate::config::{ActionMode, AppFilterMode, KnownApp};
    use crate::controller::{Phase, UiSnapshot};
    use crate::mic_monitor::MicActivity;

    fn snapshot() -> UiSnapshot {
        UiSnapshot {
            seq: 1,
            enabled: true,
            mode: ActionMode::Mute,
            fade_ms: 250,
            restore_delay_ms: 2000,
            app_filter: AppFilterMode::AnyApp,
            selected_bundle_ids: BTreeSet::new(),
            known_apps: Vec::new(),
            active_mic_apps: Vec::new(),
            phase: Phase::Listening,
            output_device_name: "WH-1000XM5".to_string(),
            output_volume_pct: Some(60),
            held_volume_pct: None,
            per_process_supported: true,
            launch_at_login: false,
        }
    }

    fn ducking(app_name: &str) -> Phase {
        Phase::Ducking {
            app_name: app_name.to_string(),
        }
    }

    fn known_app(index: usize) -> KnownApp {
        KnownApp {
            bundle_id: format!("app.{index}"),
            display_name: format!("App {index}"),
        }
    }

    #[test]
    fn status_title_names_each_state() {
        let mut snap = snapshot();
        assert_eq!(status_title(&snap), "Listening");

        snap.phase = ducking("");
        assert_eq!(status_title(&snap), "Muted for mic");

        snap.phase = ducking("ChatGPT");
        assert_eq!(status_title(&snap), "Muted for ChatGPT");

        snap.mode = ActionMode::Pause;
        assert_eq!(status_title(&snap), "Paused for ChatGPT");

        snap.phase = ducking("");
        assert_eq!(status_title(&snap), "Paused for mic");

        snap.phase = Phase::Restoring {
            app_name: "ChatGPT".to_string(),
            remaining_ms: 1400,
        };
        assert_eq!(status_title(&snap), "Restoring in 1.4 s");

        snap.phase = Phase::Disabled;
        assert_eq!(status_title(&snap), "Off");
    }

    #[test]
    fn value_labels_show_instant_at_zero() {
        assert_eq!(fade_label(0), "Instant");
        assert_eq!(fade_label(250), "250 ms");
        assert_eq!(restore_delay_label(0), "Instant");
        assert_eq!(restore_delay_label(2000), "2.0 s");
        assert_eq!(restore_delay_label(500), "0.5 s");
    }

    #[test]
    fn strip_shows_plain_volume_while_listening() {
        let levels = strip_levels(&snapshot(), Some(60));
        assert_eq!(
            levels,
            StripLevels {
                lit: 0.6,
                hold: 0.6
            }
        );
    }

    #[test]
    fn strip_keeps_the_held_level_while_muted() {
        let mut snap = snapshot();
        snap.phase = ducking("Wispr Flow");
        snap.output_volume_pct = Some(10);
        let levels = strip_levels(&snap, Some(60));
        assert_eq!(
            levels,
            StripLevels {
                lit: 0.1,
                hold: 0.6
            }
        );

        // Without a known held level, the strip shows only the live volume.
        let levels = strip_levels(&snap, None);
        assert_eq!(
            levels,
            StripLevels {
                lit: 0.1,
                hold: 0.1
            }
        );
    }

    #[test]
    fn strip_goes_dark_while_paused_but_keeps_the_level() {
        let mut snap = snapshot();
        snap.mode = ActionMode::Pause;
        snap.phase = ducking("Wispr Flow");
        let levels = strip_levels(&snap, Some(60));
        assert_eq!(
            levels,
            StripLevels {
                lit: 0.0,
                hold: 0.6
            }
        );
    }

    #[test]
    fn strip_is_empty_without_a_volume_control() {
        let mut snap = snapshot();
        snap.output_volume_pct = None;
        let levels = strip_levels(&snap, Some(60));
        assert_eq!(
            levels,
            StripLevels {
                lit: 0.0,
                hold: 0.0
            }
        );
    }

    #[test]
    fn lit_segments_cover_the_whole_strip() {
        assert_eq!(lit_segments(0.0), 0);
        assert_eq!(lit_segments(0.01), 1);
        assert_eq!(lit_segments(0.5), SEGMENTS / 2);
        assert_eq!(lit_segments(1.0), SEGMENTS);
        assert_eq!(lit_segments(1.7), SEGMENTS);
        assert_eq!(lit_segments(-0.2), 0);
    }

    #[test]
    fn app_list_preserves_all_selected_and_remembered_apps_for_scrolling() {
        let mut snap = snapshot();
        snap.known_apps = (0..10).map(known_app).collect();
        // Select 6 older apps and make a 7th live — none should ever be hidden/dropped.
        for i in 0..MAX_APP_ROWS {
            snap.selected_bundle_ids.insert(format!("app.{i}"));
        }
        snap.active_mic_apps = vec![MicActivity {
            bundle_id: "app.9".to_string(),
            display_name: "App 9".to_string(),
            pid: 1,
        }];
        let list = visible_apps(&snap);
        let names: Vec<&str> = list.iter().map(|app| app.bundle_id.as_str()).collect();
        assert_eq!(names.len(), 10);
        // Live & selected apps appear first (most recent first), followed by remaining apps.
        assert_eq!(
            names,
            [
                "app.9", "app.5", "app.4", "app.3", "app.2", "app.1", "app.0", "app.8", "app.7",
                "app.6"
            ]
        );
    }

    #[test]
    fn app_list_includes_selected_bundle_even_if_missing_from_known_apps() {
        let mut snap = snapshot();
        snap.selected_bundle_ids
            .insert("com.example.custom".to_string());
        let list = visible_apps(&snap);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].bundle_id, "com.example.custom");
        assert_eq!(list[0].display_name, "custom");
    }

    #[test]
    fn estimated_height_grows_with_the_visible_controls() {
        let mut snap = snapshot();
        let mute = estimated_popover_height(&snap);

        snap.mode = ActionMode::Pause;
        assert!(estimated_popover_height(&snap) < mute);

        snap.mode = ActionMode::Mute;
        snap.app_filter = AppFilterMode::OnlySelected;
        snap.known_apps = (0..4).map(known_app).collect();
        assert!(estimated_popover_height(&snap) > mute);
    }
}
