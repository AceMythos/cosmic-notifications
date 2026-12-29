use crate::subscriptions::notifications;
mod live;
use cosmic::app::{Core, Settings};
use cosmic::core::Auto;
use cosmic::cosmic_config::{Config, ConfigGet, ConfigSet, CosmicConfigEntry};
use cosmic::iced::event::listen_raw;
use cosmic::iced::platform_specific::runtime::wayland::layer_surface::{
    IcedMargin, IcedOutput, SctkLayerSurfaceSettings,
};
use cosmic::iced::platform_specific::shell::commands::popup::destroy_popup;
use cosmic::iced::platform_specific::shell::wayland::commands::{
    activation,
    corner_radius::corner_radius,
    layer_surface::{
        Anchor, KeyboardInteractivity, Layer, destroy_layer_surface, get_layer_surface, set_margin,
    },
};
use cosmic::iced::runtime::platform_specific::wayland::CornerRadius;
use cosmic::iced::runtime::platform_specific::wayland::popup::{SctkPopupSettings, SctkPositioner};
use cosmic::iced::widget::{column, mouse_area, rich_text, row, space};
use cosmic::iced::window::Id as SurfaceId;
use cosmic::iced::{
    self, Alignment, Background, Border, Color, Gradient, Length, Limits, Radians, Shadow,
    Subscription, Vector, gradient::Linear, id,
};
use cosmic::surface;
use cosmic::surface::action::LiveSettings;
use cosmic::widget::container as iced_container;
use cosmic::widget::{autosize, button, determinate_linear, icon, text, text_input};
use cosmic::{Application, Element, app::Task};
use cosmic_notifications_config::{NotificationsConfig, UrgencyFilter};
use cosmic_notifications_util::markup::html_to_spans;
use cosmic_notifications_util::{
    ActionId, AppInfo, AppletState, CloseReason, MAX_HISTORY, MAX_POPUPS, Notification,
    NotificationRecord,
};
use enumflags2::BitFlags;
use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::mpsc;

static HISTORY_STATE_NAME: &str = "com.system76.CosmicNotifications";

const CARD_RADIUS: f32 = 16.0;
const TILE_RADIUS: f32 = 10.0;
const POPUP_SURFACE_RADIUS: u32 = 16;

#[derive(Clone, Copy)]
struct Ui {
    surface: Background,
    on: Color,
    on_soft: Color,
    on_muted: Color,
    on_faint: Color,
    accent: Color,
    accent_hover: Color,
    accent_pressed: Color,
    on_accent: Color,
    tile: Color,
    control: Color,
    control_hover: Color,
    control_pressed: Color,
    control_border: Color,
    track: Color,
    border_strong: Color,
    shadow: Shadow,
}

impl Ui {
    fn from_theme(theme: &cosmic::Theme) -> Self {
        let cosmic = theme.cosmic();
        let surface = cosmic.background(theme.transparent);
        let base = Color::from(surface.base);
        let on = Color::from(surface.on);
        let accent = Color::from(cosmic.accent.base);
        let dark = cosmic.is_dark;
        Self {
            surface: glass_surface(base, dark),
            on,
            on_soft: alpha(on, 0.88),
            on_muted: alpha(on, 0.74),
            on_faint: alpha(on, 0.42),
            accent,
            accent_hover: Color::from(cosmic.accent.hover),
            accent_pressed: Color::from(cosmic.accent.pressed),
            on_accent: Color::from(cosmic.on_accent_color()),
            tile: alpha(on, 0.08),
            control: alpha(on, 0.075),
            control_hover: alpha(on, 0.12),
            control_pressed: alpha(on, 0.17),
            control_border: alpha(on, 0.09),
            track: alpha(on, 0.12),
            border_strong: alpha(on, 0.16),
            shadow: Shadow {
                color: Color::from_rgba8(0, 0, 0, if dark { 0.46 } else { 0.22 }),
                offset: Vector::new(0.0, 12.0),
                blur_radius: 36.0,
            },
        }
    }
}

fn alpha(color: Color, a: f32) -> Color {
    Color {
        a: a.clamp(0.0, 1.0),
        ..color
    }
}

fn mix(base: Color, tint: Color, amount: f32) -> Color {
    Color {
        r: base.r + (tint.r - base.r) * amount,
        g: base.g + (tint.g - base.g) * amount,
        b: base.b + (tint.b - base.b) * amount,
        a: base.a,
    }
}

fn glass_surface(base: Color, dark: bool) -> Background {
    let top = mix(base, Color::WHITE, if dark { 0.09 } else { 0.24 });
    let bottom = mix(base, Color::BLACK, if dark { 0.28 } else { 0.06 });
    Background::Gradient(Gradient::Linear(
        Linear::new(Radians(std::f32::consts::PI))
            .add_stop(0.0, top)
            .add_stop(0.44, base)
            .add_stop(1.0, bottom),
    ))
}

pub fn run() -> cosmic::iced::Result {
    cosmic::app::run::<CosmicNotifications>(
        Settings::default()
            .antialiasing(true)
            .client_decorations(true)
            .debug(false)
            .default_text_size(16.0)
            .scale_factor(1.0)
            .no_main_window(true)
            .exit_on_close(false),
        (),
    )?;
    Ok(())
}

#[derive(Debug, Clone)]
struct PopupSlot {
    id: SurfaceId,
    autosize_id: iced::id::Id,
    size: Option<iced::Size>,
    notif_id: u32,
}

/// One of the two notification layer surfaces: `Top` (hidden by fullscreen
/// windows) or `Overlay` (rendered over them). Each surface hosts a chain of
/// popups, one per visible popup notification: the first is parented to the
/// layer surface, each next one to the previous popup.
struct NotifSurface {
    id: SurfaceId,
    active: bool,
    popups: Vec<PopupSlot>,
}

impl NotifSurface {
    fn new() -> Self {
        Self {
            id: SurfaceId::unique(),
            active: false,
            popups: Vec::with_capacity(MAX_POPUPS),
        }
    }
}

#[derive(Debug, Clone)]
struct PopupState {
    /// Remaining time when not currently armed (or the full timeout).
    remaining_ms: u64,
    deadline: Option<Instant>,
    generation: u64,
    paused_hover: bool,
}

struct CosmicNotifications {
    live: live::State,
    core: Core,
    top: NotifSurface,
    overlay: NotifSurface,
    history: Vec<NotificationRecord>,
    /// Transient notifications (for example clipboard feedback). They are
    /// shown as popups but never enter Notification Center, the unread badge,
    /// or persisted history.
    transient: HashMap<u32, NotificationRecord>,
    known_apps: Vec<AppInfo>,
    popup_order: VecDeque<u32>,
    popup_states: HashMap<u32, PopupState>,
    popup_reply_open: Option<u32>,
    popup_reply_draft: String,
    center_open: bool,
    state_config: Option<Config>,
    notifications_id: id::Id,
    notifications_tx: Option<mpsc::Sender<notifications::Input>>,
    config: NotificationsConfig,
}

#[derive(Debug, Clone)]
enum Message {
    Live(live::Action),
    ActivateNotification(u32),
    ActionClicked(u32, ActionId),
    ActivationToken(Option<String>, u32, Option<ActionId>),
    Notification(notifications::Event),
    PopupDismiss(u32),
    PopupTimeout(u32, u64),
    PopupHover(u32, bool),
    TogglePopupReply(u32),
    PopupReplyInput(String),
    PopupReplySubmit(u32, String),
    Config(NotificationsConfig),
    Ignore,
    Surface(surface::Action<Message>),
    PopupSize(SurfaceId, iced::Size),
}

impl CosmicNotifications {
    fn send_input(&self, input: notifications::Input) {
        let Some(sender) = &self.notifications_tx else {
            return;
        };
        if let Err(err) = sender.try_send(input) {
            tracing::error!("Failed to send notification daemon input: {err}");
        }
    }

    fn applet_state(&self) -> AppletState {
        AppletState {
            do_not_disturb: self.config.do_not_disturb,
            show_popups: self.config.show_popups,
            popup_timeout: self.config.popup_timeout,
            keep_history: self.config.keep_history,
            blocked_apps: self.config.blocked_apps.clone(),
            apps: self.app_list(),
            notifications: self.history.clone(),
        }
    }

    fn app_list(&self) -> Vec<AppInfo> {
        let mut apps = self.known_apps.clone();
        for key in &self.config.blocked_apps {
            if !apps.iter().any(|app| &app.key == key) {
                apps.push(AppInfo {
                    key: key.clone(),
                    name: key.clone(),
                    icon: String::new(),
                });
            }
        }
        apps.sort_by_cached_key(|app| app.name.to_lowercase());
        apps
    }

    fn save_known_apps(&self) {
        let Some(config) = &self.state_config else {
            return;
        };
        let apps = if self.config.keep_history {
            self.known_apps.clone()
        } else {
            Vec::new()
        };
        if let Err(err) = config.set("known_apps", apps) {
            tracing::error!("Failed to save known notification apps: {err}");
        }
    }

    fn note_app(&mut self, notification: &Notification) -> bool {
        let key = notification.app_key();
        let name = notification.app_display_name();
        let icon = notification.app_icon.trim();
        if let Some(app) = self.known_apps.iter_mut().find(|app| app.key == key) {
            let mut changed = false;
            if !name.is_empty() && app.name != name {
                app.name = name;
                changed = true;
            }
            if !icon.is_empty() && app.icon != icon {
                app.icon = icon.to_string();
                changed = true;
            }
            if changed {
                self.known_apps.sort_by_cached_key(|app| app.name.to_lowercase());
                self.save_known_apps();
            }
            changed
        } else {
            self.known_apps.push(AppInfo {
                key,
                name,
                icon: icon.to_string(),
            });
            self.known_apps.sort_by_cached_key(|app| app.name.to_lowercase());
            self.save_known_apps();
            true
        }
    }

    fn is_app_blocked(&self, notification: &Notification) -> bool {
        let key = notification.app_key();
        self.config.blocked_apps.iter().any(|blocked| blocked == &key)
    }

    fn broadcast(&self) {
        self.send_input(notifications::Input::BroadcastState(
            self.applet_state().to_json(),
        ));
    }

    fn save_history(&self) {
        let Some(config) = &self.state_config else {
            return;
        };
        let records: Vec<NotificationRecord> = if self.config.keep_history {
            self.history
                .iter()
                .filter(|record| {
                    !record.ongoing && !record.notification.transient()
                })
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        if let Err(err) = config.set("history", records) {
            tracing::error!("Failed to save notification history: {err}");
        }
    }

    fn record(&self, id: u32) -> Option<&NotificationRecord> {
        self.history
            .iter()
            .find(|record| record.id() == id)
            .or_else(|| self.transient.get(&id))
    }

    fn record_mut(&mut self, id: u32) -> Option<&mut NotificationRecord> {
        if let Some(pos) = self.history.iter().position(|record| record.id() == id) {
            return self.history.get_mut(pos);
        }
        self.transient.get_mut(&id)
    }

    fn trim_history(&mut self) {
        if self.history.len() > MAX_HISTORY {
            self.history.truncate(MAX_HISTORY);
        }
        let existing: Vec<u32> = self
            .history
            .iter()
            .map(NotificationRecord::id)
            .chain(self.transient.keys().copied())
            .collect();
        self.popup_order.retain(|id| existing.contains(id));
        self.popup_states.retain(|id, _| existing.contains(id));
        if self
            .popup_reply_open
            .is_some_and(|id| !existing.contains(&id))
        {
            self.popup_reply_open = None;
            self.popup_reply_draft.clear();
        }
    }

    fn popup_allowed(&self) -> bool {
        !self.config.do_not_disturb && self.config.show_popups && !self.center_open
    }

    fn remove_popup(&mut self, id: u32) {
        self.popup_order.retain(|popup_id| *popup_id != id);
        self.popup_states.remove(&id);
        if self.popup_reply_open == Some(id) {
            self.popup_reply_open = None;
            self.popup_reply_draft.clear();
        }
    }

    fn dismiss_all_popups(&mut self) {
        for id in self.popup_order.drain(..) {
            self.popup_states.remove(&id);
        }
        self.popup_states.clear();
        let transient: Vec<u32> = self.transient.drain().map(|(id, _)| id).collect();
        for id in transient {
            self.send_input(notifications::Input::Closed(
                id,
                CloseReason::Dismissed,
            ));
        }
        self.popup_reply_open = None;
        self.popup_reply_draft.clear();
    }

    /// Drop a transient notification without touching history or applet state.
    fn drop_transient(&mut self, id: u32, reason: CloseReason) {
        if self.transient.remove(&id).is_some() {
            self.remove_popup(id);
            self.send_input(notifications::Input::Closed(id, reason));
        }
    }

    fn refresh_popup_timer(&mut self, id: u32) -> Task<Message> {
        let timeout_ms = u64::from(self.config.popup_timeout) * 1000;
        let ongoing = self.record(id).is_some_and(|record| record.ongoing);
        let reply_open = self.popup_reply_open == Some(id);
        let Some(state) = self.popup_states.get_mut(&id) else {
            return Task::none();
        };
        let should_run = timeout_ms > 0 && !ongoing && !state.paused_hover && !reply_open;
        if !should_run {
            if let Some(deadline) = state.deadline.take() {
                state.remaining_ms = deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis() as u64;
            }
            state.generation = state.generation.wrapping_add(1);
            return Task::none();
        }
        if state.deadline.is_some() {
            return Task::none();
        }
        state.generation = state.generation.wrapping_add(1);
        let generation = state.generation;
        if state.remaining_ms == 0 {
            state.remaining_ms = 50;
        }
        let wait = state.remaining_ms.max(1);
        state.deadline = Some(Instant::now() + Duration::from_millis(wait));
        Task::perform(
            tokio::time::sleep(Duration::from_millis(wait)),
            move |_| cosmic::action::app(Message::PopupTimeout(id, generation)),
        )
    }

    /// Shows `id` in the popup stack (if allowed) and resets its timer.
    fn show_popup(&mut self, id: u32, reset_timer: bool) -> Task<Message> {
        let timeout_ms = u64::from(self.config.popup_timeout) * 1000;
        if self.popup_allowed() && self.record(id).is_some() {
            if !self.popup_order.contains(&id) {
                self.popup_order.push_front(id);
                self.popup_states.insert(
                    id,
                    PopupState {
                        remaining_ms: timeout_ms,
                        deadline: None,
                        generation: 0,
                        paused_hover: false,
                    },
                );
                while self.popup_order.len() > MAX_POPUPS {
                    if let Some(dead) = self.popup_order.pop_back() {
                        self.popup_states.remove(&dead);
                        if self.popup_reply_open == Some(dead) {
                            self.popup_reply_open = None;
                            self.popup_reply_draft.clear();
                        }
                        if self.transient.remove(&dead).is_some() {
                            self.send_input(notifications::Input::Closed(
                                dead,
                                CloseReason::Expired,
                            ));
                        }
                    }
                }
            } else if reset_timer {
                let state = self.popup_states.entry(id).or_insert(PopupState {
                    remaining_ms: timeout_ms,
                    deadline: None,
                    generation: 0,
                    paused_hover: false,
                });
                state.remaining_ms = timeout_ms;
                state.deadline = None;
                state.generation = state.generation.wrapping_add(1);
            }
        }
        if self.popup_order.contains(&id) {
            self.refresh_popup_timer(id)
        } else {
            Task::none()
        }
    }


    /// Which layer a given notification belongs on, per the configured
    /// fullscreen behavior. `Overlay` renders over fullscreen windows; `Top`
    /// is hidden by them.
    fn card_layer(&self, notification: &Notification) -> Layer {
        match self.config.show_over_fullscreen {
            UrgencyFilter::None => Layer::Top,
            UrgencyFilter::All => Layer::Overlay,
            UrgencyFilter::UrgentOnly if notification.urgency() >= 2 => Layer::Overlay,
            UrgencyFilter::UrgentOnly => Layer::Top,
        }
    }

    fn surface(&self, layer: Layer) -> &NotifSurface {
        match layer {
            Layer::Overlay => &self.overlay,
            _ => &self.top,
        }
    }

    fn surface_mut(&mut self, layer: Layer) -> &mut NotifSurface {
        match layer {
            Layer::Overlay => &mut self.overlay,
            _ => &mut self.top,
        }
    }

    /// Popup ids that belong on the given layer, newest first.
    fn popups_on(&self, layer: Layer) -> Vec<u32> {
        self.popup_order
            .iter()
            .copied()
            .filter(|id| {
                self.record(*id)
                    .is_some_and(|record| self.card_layer(&record.notification) == layer)
            })
            .collect()
    }

    /// Margin for the surface on `layer`. Popups are fixed to the top-center
    /// of the active output. The top surface is pushed down by the height of
    /// the overlay popup stack so the two stacks don't overlap.
    fn margin_for(&self, layer: Layer) -> IcedMargin {
        let mut margin = IcedMargin {
            top: 8 + self.live_offset(),
            right: 8,
            bottom: 8,
            left: 8,
        };
        if layer == Layer::Top && self.overlay.active {
            // Each overlay popup plus the 8px gap the positioner puts after it.
            let offset: i32 = self
                .overlay
                .popups
                .iter()
                .filter_map(|slot| slot.size.map(|s| s.height as i32 + 8))
                .sum();
            margin.top += offset;
        }
        margin
    }

    fn create_surface(&self, layer: Layer) -> Task<Message> {
        get_layer_surface(SctkLayerSurfaceSettings {
            id: self.surface(layer).id,
            layer,
            anchor: Anchor::TOP,
            exclusive_zone: 0,
            keyboard_interactivity: KeyboardInteractivity::None,
            namespace: "notifications".to_string(),
            margin: self.margin_for(layer),
            size: Some((Some(372), Some(1))),
            output: IcedOutput::Active,
            size_limits: Limits::NONE
                .min_width(300.0)
                .min_height(1.0)
                .max_height(1920.0)
                .max_width(372.0),
            ..Default::default()
        })
    }

    /// Keep both popup stacks below the live surface as its height changes.
    fn sync_popup_margins(&self) -> Task<Message> {
        Task::batch([Layer::Overlay, Layer::Top].into_iter().filter_map(|layer| {
            let surface = self.surface(layer);
            let m = self.margin_for(layer);
            surface.active.then(|| set_margin(surface.id, m.top, m.right, m.bottom, m.left))
        }))
    }

    /// Append one popup to the chain on `layer`, showing `notif_id`.
    fn create_popup(&mut self, layer: Layer, notif_id: u32) -> Task<Message> {
        let surface = self.surface(layer);
        let (parent, anchor_rect) = match surface.popups.last() {
            None => (
                surface.id,
                iced::Rectangle {
                    x: 0,
                    y: 6,
                    width: 372,
                    height: 1,
                },
            ),
            Some(slot) => (
                slot.id,
                slot.size
                    .map(|s| iced::Rectangle {
                        x: 0,
                        y: 0,
                        width: s.width as i32,
                        height: s.height as i32,
                    })
                    .unwrap_or_default(),
            ),
        };
        let positioner = SctkPositioner {
            size: None,
            size_limits: Limits::NONE
                .min_width(300.0)
                .min_height(1.0)
                .max_height(1920.0)
                .max_width(372.0),
            anchor_rect,
            anchor: cosmic::cctk::sctk::reexports::protocols::xdg::shell::client::xdg_positioner::Anchor::Bottom,
            gravity: cosmic::cctk::sctk::reexports::protocols::xdg::shell::client::xdg_positioner::Gravity::Bottom,
            constraint_adjustment: 0,
            offset: (0, 8),
            reactive: true,
        };
        let p_id = SurfaceId::unique();
        let settings = SctkPopupSettings {
            parent,
            id: p_id,
            positioner,
            parent_size: None,
            grab: false,
            close_with_children: false,
            input_zone: None,
        };

        let auto_id = iced::id::Id::unique();
        self.surface_mut(layer).popups.push(PopupSlot {
            id: p_id,
            autosize_id: auto_id.clone(),
            size: None,
            notif_id,
        });
        let radius = CornerRadius {
            top_left: POPUP_SURFACE_RADIUS,
            top_right: POPUP_SURFACE_RADIUS,
            bottom_left: POPUP_SURFACE_RADIUS,
            bottom_right: POPUP_SURFACE_RADIUS,
        };

        Task::batch([
            cosmic::surface::surface_task(cosmic::surface::action::app_popup(
                |_| LiveSettings::default(),
                move |_: &mut CosmicNotifications| settings.clone(),
                Some(Box::new(move |app: &CosmicNotifications| {
                    let card = app.render_popup(notif_id);
                    Element::from(
                        autosize::autosize(card, auto_id.clone())
                            .min_width(300.0)
                            .min_height(40.0)
                            .max_width(372.0)
                            .max_height(1920.0),
                    )
                    .map(cosmic::Action::App)
                })),
            )),
            corner_radius(p_id, Some(radius)).discard(),
        ])
    }

    /// Create/destroy the two layer surfaces and grow/shrink their popup
    /// chains so each layer shows exactly its popup notifications.
    fn sync_surfaces(&mut self) -> Task<Message> {
        let mut tasks = vec![self.sync_live()];
        for layer in [Layer::Overlay, Layer::Top] {
            let desired = self.popups_on(layer);
            let current: Vec<u32> = self
                .surface(layer)
                .popups
                .iter()
                .map(|slot| slot.notif_id)
                .collect();
            // Keep the already-created prefix of the popup chain. A longer
            // desired chain grows from the tail once the previous popup has
            // reported its size, instead of being torn down and rebuilt on
            // every size event.
            let keep = current
                .iter()
                .zip(desired.iter())
                .take_while(|(current_id, desired_id)| current_id == desired_id)
                .count();
            while self.surface(layer).popups.len() > keep {
                if let Some(slot) = self.surface_mut(layer).popups.pop() {
                    tasks.push(destroy_popup::<Message>(slot.id).discard());
                }
            }
            let want = !desired.is_empty();
            if want && !self.surface(layer).active {
                self.surface_mut(layer).active = true;
                tasks.push(self.create_surface(layer));
            } else if !want && self.surface(layer).active {
                let surface = self.surface_mut(layer);
                surface.active = false;
                surface.popups.clear();
                tasks.push(destroy_layer_surface(surface.id));
            }
            if !want {
                continue;
            }
            let popup_count = self.surface(layer).popups.len();
            let can_add = popup_count < desired.len()
                && (popup_count == 0
                    || self
                        .surface(layer)
                        .popups
                        .last()
                        .is_some_and(|slot| slot.size.is_some()));
            if can_add {
                tasks.push(self.create_popup(layer, desired[popup_count]));
            }
        }
        tasks.push(self.sync_popup_margins());
        Task::batch(tasks)
    }

    fn add_notification(&mut self, notification: Notification) -> Task<Message> {
        if self.is_app_blocked(&notification) {
            return Task::none();
        }
        if notification.transient() {
            let record = NotificationRecord::new(notification);
            let id = record.id();
            let had_history = self.history.iter().any(|existing| existing.id() == id);
            self.history.retain(|existing| existing.id() != id);
            self.transient.insert(id, record);
            if !self.popup_allowed() {
                self.drop_transient(id, CloseReason::Expired);
                if had_history {
                    self.broadcast();
                    self.save_history();
                    return self.sync_surfaces();
                }
                return Task::none();
            }
            let timer = self.show_popup(id, true);
            if had_history {
                self.broadcast();
                self.save_history();
            }
            return Task::batch([timer, self.sync_surfaces()]);
        }
        self.note_app(&notification);
        let record = NotificationRecord::new(notification);
        let id = record.id();
        self.transient.remove(&id);
        self.history.retain(|existing| existing.id() != id);
        self.history.insert(0, record);
        self.trim_history();
        let timer = self.show_popup(id, true);
        self.broadcast();
        self.save_history();
        Task::batch([timer, self.sync_surfaces()])
    }

    fn replace_notification(&mut self, notification: Notification) -> Task<Message> {
        if self.is_app_blocked(&notification) {
            return Task::none();
        }
        let id = notification.id;
        if notification.transient() {
            let had_history = self.history.iter().any(|record| record.id() == id);
            self.history.retain(|record| record.id() != id);
            let record = NotificationRecord::new(notification);
            self.transient.insert(id, record);
            if !self.popup_allowed() {
                self.drop_transient(id, CloseReason::Expired);
                if had_history {
                    self.broadcast();
                    self.save_history();
                    return self.sync_surfaces();
                }
                return Task::none();
            }
            let timer = self.show_popup(id, true);
            if had_history {
                self.broadcast();
                self.save_history();
            }
            return Task::batch([timer, self.sync_surfaces()]);
        }
        self.note_app(&notification);
        self.transient.remove(&id);
        let Some(pos) = self.history.iter().position(|record| record.id() == id) else {
            tracing::debug!("Replacing unknown notification {id}; adding it instead");
            return self.add_notification(notification);
        };
        let old = self.history.remove(pos);
        let mut record = NotificationRecord::new(notification);
        record.reply_text = old.reply_text;
        record.updated = !record.ongoing;
        record.read = record.ongoing;
        self.history.insert(0, record);
        self.trim_history();
        let timer = self.show_popup(id, true);
        self.broadcast();
        self.save_history();
        Task::batch([timer, self.sync_surfaces()])
    }

    fn close_notification(&mut self, id: u32) -> Task<Message> {
        if self.transient.contains_key(&id) {
            self.drop_transient(id, CloseReason::CloseNotification);
            return self.sync_surfaces();
        }
        let existed = self.record(id).is_some();
        let archived = self.record(id).is_some_and(|record| record.reply_text.is_some());
        if archived {
            if let Some(record) = self.record_mut(id) {
                record.read = true;
                record.updated = false;
            }
            self.remove_popup(id);
        } else {
            self.history.retain(|record| record.id() != id);
            self.remove_popup(id);
        }
        self.send_input(notifications::Input::Closed(
            id,
            CloseReason::CloseNotification,
        ));
        if existed {
            self.broadcast();
            self.save_history();
        }
        self.sync_surfaces()
    }

    fn dismiss_notification(&mut self, id: u32) -> Task<Message> {
        if self.transient.contains_key(&id) {
            self.drop_transient(id, CloseReason::Dismissed);
            return self.sync_surfaces();
        }
        let existed = self.history.iter().any(|record| record.id() == id);
        self.history.retain(|record| record.id() != id);
        self.remove_popup(id);
        self.send_input(notifications::Input::Closed(id, CloseReason::Dismissed));
        if existed {
            self.broadcast();
            self.save_history();
        }
        self.sync_surfaces()
    }

    fn dismiss_popup(&mut self, id: u32, reason: CloseReason) -> Task<Message> {
        if self.transient.contains_key(&id) {
            self.drop_transient(id, reason);
            return self.sync_surfaces();
        }
        self.remove_popup(id);
        self.sync_surfaces()
    }

    fn clear_all(&mut self) -> Task<Message> {
        let ids: Vec<u32> = self.history.iter().map(NotificationRecord::id).collect();
        self.history.clear();
        self.dismiss_all_popups();
        for id in ids {
            self.send_input(notifications::Input::Closed(id, CloseReason::Dismissed));
        }
        self.broadcast();
        self.save_history();
        self.sync_surfaces()
    }

    fn mark_read(&mut self, id: u32) -> Task<Message> {
        let transient = self.transient.contains_key(&id);
        let Some(record) = self.record_mut(id) else {
            return Task::none();
        };
        if record.read && !record.updated {
            return Task::none();
        }
        record.read = true;
        record.updated = false;
        if !transient {
            self.broadcast();
            self.save_history();
        }
        self.sync_surfaces()
    }

    fn mark_all_read(&mut self) -> Task<Message> {
        for record in &mut self.history {
            record.read = true;
            record.updated = false;
        }
        self.dismiss_all_popups();
        self.broadcast();
        self.save_history();
        self.sync_surfaces()
    }

    fn reply_notification(&mut self, id: u32, text: String) -> Task<Message> {
        let clean = text.trim().to_string();
        if clean.is_empty() {
            return Task::none();
        }
        let transient = self.transient.contains_key(&id);
        let Some(record) = self.record_mut(id) else {
            return Task::none();
        };
        record.read = true;
        record.updated = false;
        record.reply_text = Some(clean.clone());
        self.remove_popup(id);
        if transient {
            self.transient.remove(&id);
        }
        // Tell the client about the reply, then keep the card as archived
        // history. KNotifications follows up with CloseNotification, which we
        // still acknowledge while preserving this replied card.
        self.send_input(notifications::Input::Replied(id, clean));
        if !transient {
            self.broadcast();
            self.save_history();
        }
        self.sync_surfaces()
    }

    fn default_action_for(notification: &Notification) -> Option<ActionId> {
        notification
            .actions
            .iter()
            .any(|(action, _)| matches!(action, ActionId::Default))
            .then_some(ActionId::Default)
    }

    fn request_activation(&mut self, id: u32, action: Option<ActionId>) -> Task<Message> {
        let surface_id = self
            .record(id)
            .map(|record| self.surface(self.card_layer(&record.notification)).id)
            .unwrap_or(self.top.id);
        activation::request_token(Some(String::from(Self::APP_ID)), Some(surface_id)).map(
            move |token| cosmic::Action::App(Message::ActivationToken(token, id, action.clone())),
        )
    }

    fn activate_default(&mut self, id: u32) -> Task<Message> {
        let Some(record) = self.record(id) else {
            return Task::none();
        };
        if let Some(action) = Self::default_action_for(&record.notification) {
            return self.request_activation(id, Some(action));
        }
        self.mark_read(id)
    }

    fn handle_action(&mut self, id: u32, action: ActionId, token: String) -> Task<Message> {
        let transient = self.transient.contains_key(&id);
        let Some(record) = self.record(id) else {
            return Task::none();
        };
        if matches!(&action, ActionId::Custom(key) if key == "inline-reply") {
            return Task::none();
        }
        let resident = record.notification.resident();
        if let Some(record) = self.record_mut(id) {
            record.read = true;
            record.updated = false;
        }
        self.send_input(notifications::Input::Activated {
            token,
            id,
            action: action.to_string(),
        });
        if resident {
            self.remove_popup(id);
        } else {
            self.history.retain(|record| record.id() != id);
            self.transient.remove(&id);
            self.remove_popup(id);
            self.send_input(notifications::Input::Closed(id, CloseReason::Dismissed));
        }
        if !transient {
            self.broadcast();
            self.save_history();
        }
        self.sync_surfaces()
    }

    fn handle_config(&mut self, config: NotificationsConfig) -> Task<Message> {
        let previous = self.config.clone();
        self.config = config;
        let mut tasks = Vec::new();
        let suppress = (!previous.do_not_disturb && self.config.do_not_disturb)
            || (previous.show_popups && !self.config.show_popups);
        if suppress {
            self.dismiss_all_popups();
        }
        if previous.popup_timeout != self.config.popup_timeout {
            let timeout_ms = u64::from(self.config.popup_timeout) * 1000;
            let ids: Vec<u32> = self.popup_order.iter().copied().collect();
            for id in ids {
                if let Some(state) = self.popup_states.get_mut(&id) {
                    state.remaining_ms = timeout_ms;
                    state.deadline = None;
                    state.generation = state.generation.wrapping_add(1);
                }
                tasks.push(self.refresh_popup_timer(id));
            }
        }
        if previous.keep_history != self.config.keep_history {
            self.save_history();
            self.save_known_apps();
        }
        if previous.blocked_apps != self.config.blocked_apps {
            let blocked_apps = self.config.blocked_apps.clone();
            let is_blocked_key = |record: &NotificationRecord| {
                blocked_apps.contains(&record.notification.app_key())
            };
            let blocked_history: Vec<u32> = self
                .history
                .iter()
                .filter(|record| is_blocked_key(record))
                .map(NotificationRecord::id)
                .collect();
            let blocked_transient: Vec<u32> = self
                .transient
                .values()
                .filter(|record| is_blocked_key(record))
                .map(NotificationRecord::id)
                .collect();
            if !blocked_history.is_empty() || !blocked_transient.is_empty() {
                self.history.retain(|record| !is_blocked_key(record));
                self.transient.retain(|_, record| !is_blocked_key(record));
                for id in blocked_history.iter().chain(blocked_transient.iter()) {
                    self.remove_popup(*id);
                }
                for id in blocked_history.iter().chain(blocked_transient.iter()) {
                    self.send_input(notifications::Input::Closed(*id, CloseReason::Dismissed));
                }
                if !blocked_history.is_empty() {
                    self.save_history();
                }
            }
        }
        self.broadcast();
        tasks.push(self.sync_surfaces());
        Task::batch(tasks)
    }

    fn handle_applet_command(&mut self, command: notifications::AppletCommand) -> Task<Message> {
        use notifications::AppletCommand;
        match command {
            AppletCommand::Activate { id, action } => {
                if matches!(&action, ActionId::Custom(key) if key == "inline-reply") {
                    Task::none()
                } else {
                    self.request_activation(id, Some(action))
                }
            }
            AppletCommand::Reply { id, text } => self.reply_notification(id, text),
            AppletCommand::MarkRead(id) => self.mark_read(id),
            AppletCommand::MarkAllRead => self.mark_all_read(),
            AppletCommand::Dismiss(id) => self.dismiss_notification(id),
            AppletCommand::ClearAll => self.clear_all(),
            AppletCommand::SetCenterOpen(open) => {
                self.center_open = open;
                if open {
                    self.dismiss_all_popups();
                }
                self.sync_surfaces()
            }
            AppletCommand::RequestState => {
                self.broadcast();
                Task::none()
            }
        }
    }

    fn render_popup(&self, id: u32) -> Element<'_, Message> {
        let Some(record) = self.record(id) else {
            return space::horizontal().height(1).into();
        };
        self.card_view(record)
    }

    fn card_view<'a>(&'a self, record: &'a NotificationRecord) -> Element<'a, Message> {
        let ui = Ui::from_theme(self.core.system_theme());
        let notification = &record.notification;
        let id = notification.id;
        let unread = !record.read;

        let icon_el: Element<'a, Message> = if let Some(icon) = notification.notification_icon() {
            Element::from(icon.size(19))
        } else {
            Element::from(
                icon::from_name("cosmic-applet-notification-symbolic")
                    .size(18)
                    .symbolic(true),
            )
        };
        let icon_box = iced_container(icon_el)
            .width(Length::Fixed(36.0))
            .height(Length::Fixed(36.0))
            .center_x(Length::Fixed(36.0))
            .center_y(Length::Fixed(36.0))
            .class(cosmic::theme::Container::custom(move |_| {
                iced_container::Style {
                    background: Some(Background::Color(ui.tile)),
                    text_color: Some(ui.on_soft),
                    icon_color: Some(ui.on_soft),
                    border: Border {
                        radius: TILE_RADIUS.into(),
                        ..Default::default()
                    },
                    ..Default::default()
                }
            }));

        let mut meta = row![].spacing(6).align_y(Alignment::Center);
        if unread {
            meta = meta.push(
                iced_container(space::horizontal().width(7).height(7)).class(
                    cosmic::theme::Container::custom(move |_| iced_container::Style {
                        background: Some(Background::Color(ui.accent)),
                        border: Border {
                            radius: 4.0.into(),
                            ..Default::default()
                        },
                        ..Default::default()
                    }),
                ),
            );
        }
        meta = meta
            .push(label_font(
                &notification.app_name,
                11.5,
                if unread { ui.on_soft } else { ui.on_muted },
                cosmic::font::semibold(),
            ))
            .push(label("·", 11.5, ui.on_faint))
            .push(label(relative_time(notification.time), 11.5, ui.on_muted));
        if unread && record.updated {
            meta = meta.push(
                iced_container(label_font(
                    "UPDATED",
                    9.0,
                    ui.on_accent,
                    cosmic::font::semibold(),
                ))
                .padding([2, 6])
                .class(cosmic::theme::Container::custom(move |_| {
                    iced_container::Style {
                        background: Some(Background::Color(ui.accent)),
                        text_color: Some(ui.on_accent),
                        border: Border {
                            radius: 6.0.into(),
                            ..Default::default()
                        },
                        ..Default::default()
                    }
                })),
            );
        }

        let mut body = column![
            meta,
            label_font(
                notification.summary.lines().next().unwrap_or_default(),
                14.5,
                if unread { ui.on } else { ui.on_soft },
                cosmic::font::semibold(),
            ),
        ]
        .spacing(3)
        .width(Length::Fill);
        if !notification.body.is_empty() {
            body = body.push(
                Element::from(
                    rich_text(html_to_spans(&notification.body))
                        .size(13.0)
                        .line_height(1.38)
                        .class(cosmic::theme::Text::Color(ui.on_muted))
                        .width(Length::Fill),
                )
                .map(|_: ()| Message::Ignore),
            );
        }
        if let Some(progress) = record.progress {
            body = body.push(
                row![
                    determinate_linear(f32::from(progress) / 100.0)
                        .width(Length::Fill)
                        .girth(5.0)
                        .bar_color(ui.accent)
                        .track_color(ui.track)
                        .border_radius(3.0),
                    label_font(
                        format!("{progress}%"),
                        11.5,
                        ui.accent,
                        cosmic::font::semibold(),
                    ),
                ]
                .spacing(8)
                .align_y(Alignment::Center)
                .padding([7, 0, 0, 0]),
            );
        }
        if let Some(reply) = &record.reply_text {
            let arrow = iced_container(
                icon::from_name("go-next-symbolic")
                    .size(13)
                    .symbolic(true),
            )
            .padding(0)
            .class(cosmic::theme::Container::custom(move |_| {
                iced_container::Style {
                    icon_color: Some(ui.accent),
                    ..Default::default()
                }
            }));
            body = body.push(
                row![arrow, label(format!("You: {reply}"), 12.5, ui.on_soft)]
                    .spacing(6)
                    .align_y(Alignment::Start)
                    .padding([6, 0, 0, 0]),
            );
        }

        let content = mouse_area(body).on_press(Message::ActivateNotification(id));
        let dismiss = button::custom(
            icon::from_name("window-close-symbolic")
                .size(15)
                .symbolic(true),
        )
        .on_press(Message::PopupDismiss(id))
        .padding(0)
        .width(Length::Fixed(28.0))
        .height(Length::Fixed(28.0))
        .class(cosmic::theme::Button::Custom {
            active: Box::new(move |_focused, _theme| button::Style {
                background: None,
                border_radius: 14.0.into(),
                icon_color: Some(ui.on_muted),
                ..button::Style::new()
            }),
            hovered: Box::new(move |_focused, _theme| button::Style {
                background: Some(Background::Color(ui.control_hover)),
                border_radius: 14.0.into(),
                icon_color: Some(ui.on),
                ..button::Style::new()
            }),
            pressed: Box::new(move |_focused, _theme| button::Style {
                background: Some(Background::Color(ui.control_pressed)),
                border_radius: 14.0.into(),
                icon_color: Some(ui.on),
                ..button::Style::new()
            }),
            disabled: Box::new(move |_theme| button::Style {
                background: None,
                border_radius: 14.0.into(),
                icon_color: Some(ui.on_faint),
                ..button::Style::new()
            }),
        });

        let top = row![icon_box, content, dismiss]
            .spacing(10)
            .align_y(Alignment::Start)
            .width(Length::Fill);

        let mut card = column![top].spacing(0).width(Length::Fill);

        let mut actions = row![].spacing(7).align_y(Alignment::Center);
        let mut has_actions = false;
        for (action, action_label) in &notification.actions {
            if matches!(action, ActionId::Default) {
                continue;
            }
            let message = if matches!(action, ActionId::Custom(key) if key == "inline-reply") {
                Message::TogglePopupReply(id)
            } else {
                Message::ActionClicked(id, action.clone())
            };
            actions = actions.push(pill(action_label, false, message));
            has_actions = true;
        }
        if has_actions {
            card = card.push(iced_container(actions).padding([10, 0, 0, 0]));
        }

        if self.popup_reply_open == Some(id) && notification.has_inline_reply() {
            let placeholder = notification
                .reply_placeholder()
                .map(str::to_string)
                .unwrap_or_else(|| {
                    format!(
                        "Reply to {}…",
                        notification.summary.lines().next().unwrap_or_default()
                    )
                });
            let input = text_input(placeholder, self.popup_reply_draft.as_str())
                .on_input(Message::PopupReplyInput)
                .on_submit(move |text| Message::PopupReplySubmit(id, text))
                .padding([8, 11])
                .size(13.0)
                .width(Length::Fill)
                .style(cosmic::theme::TextInput::Default);
            let draft = self.popup_reply_draft.trim().to_string();
            let send = reply_submit_button(notification, Message::PopupReplySubmit(id, draft));
            card = card.push(
                row![input, send]
                    .spacing(6)
                    .align_y(Alignment::Center)
                    .padding([9, 0, 0, 0])
                    .width(Length::Fill),
            );
        }

        let card = iced_container(card)
            .width(Length::Fill)
            .padding([12, 12])
            .class(cosmic::theme::Container::custom(move |_| {
                iced_container::Style {
                    background: Some(ui.surface),
                    text_color: Some(ui.on_soft),
                    icon_color: Some(ui.on_soft),
                    border: Border {
                        radius: CARD_RADIUS.into(),
                        width: 1.0,
                        color: ui.border_strong,
                    },
                    shadow: ui.shadow,
                    ..Default::default()
                }
            }));
        mouse_area(card)
            .on_press(Message::ActivateNotification(id))
            .on_enter(Message::PopupHover(id, true))
            .on_exit(Message::PopupHover(id, false))
            .into()
    }
}

fn label<'a>(value: impl Into<Cow<'a, str>> + 'a, size: f32, color: Color) -> Element<'a, Message> {
    text::text(value)
        .size(size)
        .class(cosmic::theme::Text::Color(color))
        .into()
}

fn label_font<'a>(
    value: impl Into<Cow<'a, str>> + 'a,
    size: f32,
    color: Color,
    font: cosmic::font::Font,
) -> Element<'a, Message> {
    text::text(value)
        .size(size)
        .font(font)
        .class(cosmic::theme::Text::Color(color))
        .into()
}

fn relative_time(time: SystemTime) -> String {
    let Ok(duration) = SystemTime::now().duration_since(time) else {
        return "Just now".to_string();
    };
    let seconds = duration.as_secs();
    if seconds < 45 {
        "Just now".to_string()
    } else {
        let minutes = (seconds + 30) / 60;
        if minutes < 60 {
            format!("{minutes} min ago")
        } else {
            let hours = minutes / 60;
            if hours < 24 {
                format!("{hours} hr ago")
            } else {
                let days = hours / 24;
                format!("{days} d ago")
            }
        }
    }
}

fn pill<'a>(value: impl Into<Cow<'a, str>> + 'a, primary: bool, on_press: Message) -> Element<'a, Message> {
    let ui = Ui::from_theme(&cosmic::theme::active());
    let text_color = if primary { ui.on_accent } else { ui.on_soft };
    let active_bg = if primary { ui.accent } else { ui.control };
    let hover_bg = if primary {
        ui.accent_hover
    } else {
        ui.control_hover
    };
    let pressed_bg = if primary {
        ui.accent_pressed
    } else {
        ui.control_pressed
    };
    let border_width = if primary { 0.0 } else { 1.0 };
    let border_color = if primary {
        Color::TRANSPARENT
    } else {
        ui.control_border
    };
    button::custom(label_font(
        value,
        12.5,
        text_color,
        cosmic::font::semibold(),
    ))
    .on_press(on_press)
    .padding([6, 13])
    .class(cosmic::theme::Button::Custom {
        active: Box::new(move |_focused, _theme| button::Style {
            background: Some(Background::Color(active_bg)),
            border_radius: 14.0.into(),
            border_width,
            border_color,
            text_color: Some(text_color),
            ..button::Style::new()
        }),
        hovered: Box::new(move |_focused, _theme| button::Style {
            background: Some(Background::Color(hover_bg)),
            border_radius: 14.0.into(),
            border_width,
            border_color,
            text_color: Some(if primary { ui.on_accent } else { ui.on }),
            ..button::Style::new()
        }),
        pressed: Box::new(move |_focused, _theme| button::Style {
            background: Some(Background::Color(pressed_bg)),
            border_radius: 14.0.into(),
            border_width,
            border_color,
            text_color: Some(if primary { ui.on_accent } else { ui.on }),
            ..button::Style::new()
        }),
        disabled: Box::new(move |_theme| button::Style {
            background: Some(Background::Color(active_bg)),
            border_radius: 14.0.into(),
            border_width,
            border_color,
            text_color: Some(text_color),
            ..button::Style::new()
        }),
    })
    .into()
}

fn reply_submit_button<'a>(
    notification: &'a Notification,
    on_press: Message,
) -> Element<'a, Message> {
    let ui = Ui::from_theme(&cosmic::theme::active());
    let submit_text = notification.reply_submit_text().unwrap_or("Send");
    let icon_name = notification.reply_submit_icon();
    let child: Element<'a, Message> = if let Some(icon_name) = icon_name {
        if notification.reply_submit_text().is_some() {
            row![
                icon::from_name(icon_name).size(15).symbolic(true),
                label_font(submit_text, 12.5, ui.on_accent, cosmic::font::semibold()),
            ]
            .spacing(5)
            .align_y(Alignment::Center)
            .into()
        } else {
            icon::from_name(icon_name)
                .size(16)
                .symbolic(true)
                .into()
        }
    } else {
        label_font(submit_text, 12.5, ui.on_accent, cosmic::font::semibold())
    };
    button::custom(child)
        .on_press(on_press)
        .padding([7, 13])
        .class(cosmic::theme::Button::Custom {
            active: Box::new(move |_focused, _theme| button::Style {
                background: Some(Background::Color(ui.accent)),
                border_radius: 14.0.into(),
                icon_color: Some(ui.on_accent),
                text_color: Some(ui.on_accent),
                ..button::Style::new()
            }),
            hovered: Box::new(move |_focused, _theme| button::Style {
                background: Some(Background::Color(ui.accent_hover)),
                border_radius: 14.0.into(),
                icon_color: Some(ui.on_accent),
                text_color: Some(ui.on_accent),
                ..button::Style::new()
            }),
            pressed: Box::new(move |_focused, _theme| button::Style {
                background: Some(Background::Color(ui.accent_pressed)),
                border_radius: 14.0.into(),
                icon_color: Some(ui.on_accent),
                text_color: Some(ui.on_accent),
                ..button::Style::new()
            }),
            disabled: Box::new(move |_theme| button::Style {
                background: Some(Background::Color(alpha(ui.accent, 0.35))),
                border_radius: 14.0.into(),
                icon_color: Some(alpha(ui.on_accent, 0.55)),
                text_color: Some(alpha(ui.on_accent, 0.55)),
                ..button::Style::new()
            }),
        })
        .into()
}

impl cosmic::Application for CosmicNotifications {
    type Message = Message;
    type Executor = cosmic::executor::single::Executor;
    type Flags = ();
    const APP_ID: &'static str = "com.system76.CosmicNotifications";

    fn init(mut core: Core, _flags: ()) -> (Self, Task<Message>) {
        core.set_auto_blur(Auto::System | Auto::Popup | Auto::Window);
        core.set_auto_corner_radius(BitFlags::empty());
        core.set_app_type(cosmic::core::AppType::System);
        let helper = Config::new(
            cosmic_notifications_config::ID,
            NotificationsConfig::VERSION,
        )
        .ok();

        let config: NotificationsConfig = helper
            .as_ref()
            .map(|helper| {
                NotificationsConfig::get_entry(helper).unwrap_or_else(|(errors, config)| {
                    for err in errors {
                        if err.is_err() {
                            tracing::error!("{:?}", err);
                        }
                    }
                    config
                })
            })
            .unwrap_or_default();
        let state_config = Config::new_state(HISTORY_STATE_NAME, 1).ok();
        let mut history: Vec<NotificationRecord> = if config.keep_history {
            state_config
                .as_ref()
                .and_then(|config| config.get::<Vec<NotificationRecord>>("history").ok())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        history.retain(|record| !record.ongoing && !record.notification.transient());
        history.truncate(MAX_HISTORY);
        let mut known_apps: Vec<AppInfo> = if config.keep_history {
            state_config
                .as_ref()
                .and_then(|config| config.get::<Vec<AppInfo>>("known_apps").ok())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        known_apps.sort_by_cached_key(|app| app.name.to_lowercase());
        (
            CosmicNotifications {
                core,
                top: NotifSurface::new(),
                overlay: NotifSurface::new(),
                config,
                notifications_id: id::Id::new("Notifications"),
                notifications_tx: None,
                history,
                transient: HashMap::new(),
                known_apps,
                popup_order: VecDeque::new(),
                popup_states: HashMap::new(),
                popup_reply_open: None,
                popup_reply_draft: String::new(),
                center_open: false,
                live: live::State::default(),
                state_config,
            },
            Task::none(),
        )
    }

    fn core(&self) -> &Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }

    fn view(&self) -> Element<Self::Message> {
        unimplemented!();
    }

    #[allow(clippy::too_many_lines)]
    fn update(&mut self, message: Message) -> Task<Self::Message> {
        match message {
            Message::Live(action) => return self.update_live(action),
            Message::ActivateNotification(id) => {
                return self.activate_default(id);
            }
            Message::ActionClicked(id, action) => {
                if matches!(&action, ActionId::Custom(key) if key == "inline-reply") {
                    return self.toggle_popup_reply(id);
                }
                return self.request_activation(id, Some(action));
            }
            Message::ActivationToken(token, id, action) => {
                if let Some(token) = token {
                    if let Some(action) = action {
                        return self.handle_action(id, action, token);
                    }
                } else {
                    tracing::error!("Failed to get activation token for clicked notification.");
                }
            }
            Message::Notification(event) => match event {
                notifications::Event::Notification(notification) => {
                    return self.add_notification(notification);
                }
                notifications::Event::Replace(notification) => {
                    return self.replace_notification(notification);
                }
                notifications::Event::CloseNotification(id) => {
                    return self.close_notification(id);
                }
                notifications::Event::Ready(tx) => {
                    self.notifications_tx = Some(tx);
                    self.broadcast();
                }
                notifications::Event::AppletCommand(command) => {
                    return self.handle_applet_command(command);
                }
                notifications::Event::AppletConnected => {
                    self.center_open = false;
                    self.broadcast();
                    return self.sync_live();
                }
            },
            Message::PopupDismiss(id) => {
                return self.dismiss_popup(id, CloseReason::Dismissed);
            }
            Message::PopupTimeout(id, generation) => {
                let valid = self.popup_states.get(&id).is_some_and(|state| {
                    state.generation == generation && state.deadline.is_some()
                });
                if valid {
                    return self.dismiss_popup(id, CloseReason::Expired);
                }
            }
            Message::PopupHover(id, inside) => {
                let Some(state) = self.popup_states.get_mut(&id) else {
                    return Task::none();
                };
                if inside && !state.paused_hover {
                    state.paused_hover = true;
                    return self.refresh_popup_timer(id);
                } else if !inside && state.paused_hover {
                    state.paused_hover = false;
                    return self.refresh_popup_timer(id);
                }
            }
            Message::TogglePopupReply(id) => {
                return self.toggle_popup_reply(id);
            }
            Message::PopupReplyInput(text) => {
                self.popup_reply_draft = text;
            }
            Message::PopupReplySubmit(id, text) => {
                return self.reply_notification(id, text);
            }
            Message::Config(config) => {
                return self.handle_config(config);
            }
            Message::Ignore => {}
            Message::Surface(a) => {
                return cosmic::task::message(cosmic::Action::Surface(a));
            }
            Message::PopupSize(id, mut size) => {
                if self.live.id == Some(id) {
                    // The layer includes transparent space between cards and around Collapse.
                    // Whole-window blur would expose the rectangular layer bounds.
                    return iced::platform_specific::shell::wayland::commands::blur::blur(id, None)
                        .discard();
                }
                let Some(slot) = self
                    .top
                    .popups
                    .iter_mut()
                    .chain(self.overlay.popups.iter_mut())
                    .find(|slot| slot.id == id)
                else {
                    return Task::none();
                };
                size.width = size.width.max(1.0);
                size.height = size.height.max(1.0);
                slot.size = Some(size);
                let radius = CornerRadius {
                    top_left: POPUP_SURFACE_RADIUS,
                    top_right: POPUP_SURFACE_RADIUS,
                    bottom_left: POPUP_SURFACE_RADIUS,
                    bottom_right: POPUP_SURFACE_RADIUS,
                };
                return Task::batch([
                    corner_radius(id, Some(radius)).discard(),
                    self.sync_surfaces(),
                ]);
            }
        }
        Task::none()
    }

    fn view_window(&self, id: SurfaceId) -> Element<Message> {
        if self.live.id == Some(id) {
            return self.live.view();
        }
        space::horizontal()
            .width(Length::Fill)
            .height(Length::Fixed(300.0))
            .into()
    }

    fn subscription(&self) -> Subscription<Message> {
        Subscription::batch(vec![
            self.live.frames(),
            crate::live_alerts::live_alerts().map(|event| Message::Live(live::Action::Event(event))),
            listen_raw(|e, _, id| match e {
                iced::Event::Mouse(iced::mouse::Event::CursorEntered) => {
                    Some(Message::Live(live::Action::Hover(id, true)))
                }
                iced::Event::Mouse(iced::mouse::Event::CursorLeft) => {
                    Some(Message::Live(live::Action::Hover(id, false)))
                }
                iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
                    key: iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape), ..
                }) => Some(Message::Live(live::Action::Collapse(id))),
                cosmic::iced::Event::Window(iced::window::Event::Opened { position: _, size }) => {
                    Some(Message::PopupSize(id, size))
                }
                cosmic::iced::Event::Window(iced::window::Event::Resized(s)) => {
                    Some(Message::PopupSize(id, s))
                }
                _ => None,
            }),
            self.core
                .watch_config(cosmic_notifications_config::ID)
                .map(|u| {
                    for why in u
                        .errors
                        .into_iter()
                        .filter(cosmic::cosmic_config::Error::is_err)
                    {
                        tracing::error!(?why, "config load error");
                    }
                    Message::Config(u.config)
                }),
            notifications::notifications().map(Message::Notification),
        ])
    }
}

impl CosmicNotifications {
    fn toggle_popup_reply(&mut self, id: u32) -> Task<Message> {
        let mut tasks = Vec::new();
        if self.popup_reply_open == Some(id) {
            self.popup_reply_open = None;
            self.popup_reply_draft.clear();
            tasks.push(self.refresh_popup_timer(id));
        } else {
            let previous = self.popup_reply_open.replace(id);
            self.popup_reply_draft.clear();
            if let Some(previous) = previous {
                if previous != id {
                    tasks.push(self.refresh_popup_timer(previous));
                }
            }
            tasks.push(self.refresh_popup_timer(id));
        }
        Task::batch(tasks)
    }
}
