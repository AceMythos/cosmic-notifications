use super::*;
use crate::live_alerts::{Command, Event, LiveAlerts, LiveKind, MediaAlert, TransferState};
use cosmic::iced::advanced::text::{Ellipsize, EllipsizeHeightLimit, Wrapping};
use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget,
    layout, mouse, overlay, renderer, widget,
};
use cosmic::iced::platform_specific::shell::wayland::commands::blur::blur;
use cosmic::iced::platform_specific::shell::wayland::commands::layer_surface::{
    set_input_zone, set_keyboard_interactivity,
};
use cosmic::iced::widget::{column, slider};
use cosmic::iced::{Event as UiEvent, Rectangle, Size};
use std::rc::Rc;

/// Lays `content` out at a fixed target size regardless of the parent limits.
///
/// The live-alert surface stays at a fixed size; only the visible island grows
/// or shrinks inside it. If the card were laid out against the current island
/// bounds, every animation frame would reflow/squash text and controls to fit
/// the intermediate height. Instead the card keeps its full target layout and
/// the shrinking/growing island clips it.
struct FixedStage<'a> {
    content: Element<'a, Message>,
    size: Size,
}

impl<'a> FixedStage<'a> {
    fn new(content: impl Into<Element<'a, Message>>, size: (u32, u32)) -> Self {
        Self {
            content: content.into(),
            size: Size::new(size.0 as f32, size.1 as f32),
        }
    }
}

impl Widget<Message, cosmic::Theme, cosmic::Renderer> for FixedStage<'_> {
    fn tag(&self) -> widget::tree::Tag {
        self.content.as_widget().tag()
    }

    fn state(&self) -> widget::tree::State {
        self.content.as_widget().state()
    }

    fn children(&self) -> Vec<widget::Tree> {
        self.content.as_widget().children()
    }

    fn diff(&mut self, tree: &mut widget::Tree) {
        self.content.as_widget_mut().diff(tree);
    }

    fn size(&self) -> Size<Length> {
        Size {
            width: Length::Fixed(self.size.width),
            height: Length::Fixed(self.size.height),
        }
    }

    fn layout(
        &mut self,
        tree: &mut widget::Tree,
        renderer: &cosmic::Renderer,
        _limits: &layout::Limits,
    ) -> layout::Node {
        let limits = layout::Limits::new(Size::ZERO, self.size);
        let node = self
            .content
            .as_widget_mut()
            .layout(tree, renderer, &limits);
        layout::Node::with_children(self.size, vec![node])
    }

    fn operate(
        &mut self,
        tree: &mut widget::Tree,
        layout: Layout<'_>,
        renderer: &cosmic::Renderer,
        operation: &mut dyn widget::Operation,
    ) {
        self.content.as_widget_mut().operate(
            tree,
            layout.children().next().unwrap(),
            renderer,
            operation,
        );
    }

    fn update(
        &mut self,
        tree: &mut widget::Tree,
        event: &UiEvent,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &cosmic::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        self.content.as_widget_mut().update(
            tree,
            event,
            layout.children().next().unwrap(),
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &widget::Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &cosmic::Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            tree,
            layout.children().next().unwrap(),
            cursor,
            viewport,
            renderer,
        )
    }

    fn draw(
        &self,
        tree: &widget::Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();

        if let Some(clipped_viewport) = bounds.intersection(viewport) {
            self.content.as_widget().draw(
                tree,
                renderer,
                theme,
                style,
                layout.children().next().unwrap(),
                cursor,
                &clipped_viewport,
            );
        }
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut widget::Tree,
        layout: Layout<'b>,
        renderer: &cosmic::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, cosmic::Theme, cosmic::Renderer>> {
        self.content.as_widget_mut().overlay(
            tree,
            layout.children().next().unwrap(),
            renderer,
            viewport,
            translation,
        )
    }
}

impl<'a> From<FixedStage<'a>> for Element<'a, Message> {
    fn from(stage: FixedStage<'a>) -> Self {
        Element::new(stage)
    }
}

const IDLE: Duration = Duration::from_secs(2);
const OPEN: Duration = Duration::from_millis(280);
const CLOSE: Duration = Duration::from_millis(220);
const WIDTH: f32 = 396.0;
const SURFACE_WIDTH: u32 = WIDTH as u32;
const SURFACE_HEIGHT: u32 = 640;
const COMPACT_HEIGHT: u32 = 38;
const COMPACT_RADIUS: u32 = 19;
const EXPANDED_RADIUS: u32 = 28;

/// Input region for the visible island inside the fixed-size layer surface.
fn island_rect(size: (u32, u32)) -> Rectangle {
    Rectangle {
        x: (SURFACE_WIDTH as f32 - size.0 as f32) / 2.0,
        y: 0.0,
        width: size.0 as f32,
        height: size.1 as f32,
    }
}

/// Tile a rounded rectangle with pixel-aligned rectangles so a Wayland region
/// can follow the island's rounded corners.
fn rounded_rect_region(rect: Rectangle, radius: u32) -> Vec<Rectangle> {
    let x = rect.x.round() as i32;
    let y = rect.y.round() as i32;
    let width = rect.width.round() as i32;
    let height = rect.height.round() as i32;
    if width <= 0 || height <= 0 {
        return Vec::new();
    }
    let radius = (radius as i32).clamp(0, width.min(height) / 2);
    if radius == 0 {
        return vec![Rectangle {
            x: x as f32,
            y: y as f32,
            width: width as f32,
            height: height as f32,
        }];
    }
    let inset_at = |dy: i32| -> i32 {
        let cy = radius as f32 - (dy as f32 + 0.5);
        let reach = (radius as f32 * radius as f32 - cy * cy).max(0.0).sqrt();
        (radius as f32 - reach).ceil() as i32
    };
    let mut rects = Vec::with_capacity((radius * 2 + 1) as usize);
    for dy in 0..radius {
        let inset = inset_at(dy);
        rects.push(Rectangle {
            x: (x + inset) as f32,
            y: (y + dy) as f32,
            width: (width - 2 * inset) as f32,
            height: 1.0,
        });
    }
    let middle = height - radius * 2;
    if middle > 0 {
        rects.push(Rectangle {
            x: x as f32,
            y: (y + radius) as f32,
            width: width as f32,
            height: middle as f32,
        });
    }
    for dy in 0..radius {
        let inset = inset_at(dy);
        rects.push(Rectangle {
            x: (x + inset) as f32,
            y: (y + height - 1 - dy) as f32,
            width: (width - 2 * inset) as f32,
            height: 1.0,
        });
    }
    rects
}

/// Blur region for the visible island when frosted blur is active.
fn live_blur_region(size: (u32, u32), radius: u32) -> Option<Vec<Rectangle>> {
    cosmic::theme::active()
        .transparent
        .then(|| rounded_rect_region(island_rect(size), radius))
}

#[derive(Clone, Copy)]
struct Palette {
    on: Color,
    muted: Color,
    soft: Color,
    inverse: Color,
    accent: Color,
    accent_hover: Color,
    accent_pressed: Color,
    on_accent: Color,
    control: Color,
    control_hover: Color,
    control_pressed: Color,
    subtle: Color,
    is_dark: bool,
}

impl Palette {
    fn from_theme(theme: &cosmic::Theme) -> Self {
        let cosmic = theme.cosmic();
        let surface = cosmic.background(theme.transparent);
        let on = Color::from(surface.on);
        Self {
            on,
            muted: alpha(on, 0.64),
            soft: alpha(on, 0.82),
            inverse: if cosmic.is_dark {
                Color::from_rgb8(12, 12, 14)
            } else {
                Color::WHITE
            },
            accent: Color::from(cosmic.accent.base),
            accent_hover: Color::from(cosmic.accent.hover),
            accent_pressed: Color::from(cosmic.accent.pressed),
            on_accent: Color::from(cosmic.accent.on),
            control: alpha(on, 0.09),
            control_hover: alpha(on, 0.15),
            control_pressed: alpha(on, 0.22),
            subtle: alpha(on, 0.06),
            is_dark: cosmic.is_dark,
        }
    }

    fn tint(self, kind: LiveKind) -> Color {
        let tint = match kind {
            LiveKind::Timer | LiveKind::Transfer => Color::from_rgb8(105, 170, 255),
            LiveKind::Message => Color::from_rgb8(145, 229, 178),
            LiveKind::Pairing => Color::from_rgb8(255, 194, 100),
            LiveKind::Media => Color::from_rgb8(239, 169, 214),
        };
        if self.is_dark {
            tint
        } else {
            Color::from_rgba(tint.r * 0.58, tint.g * 0.58, tint.b * 0.58, 1.0)
        }
    }
}

fn clamped_radius(desired: u32, size: (u32, u32)) -> u32 {
    desired.min(size.0 / 2).min(size.1 / 2)
}

fn file_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let value = bytes as f64;
    if value >= GIB {
        format!("{:.1} GB", value / GIB)
    } else if value >= MIB {
        format!("{:.1} MB", value / MIB)
    } else if value >= KIB {
        format!("{:.0} KB", value / KIB)
    } else {
        format!("{bytes} B")
    }
}

#[derive(Clone, Copy)]
struct Motion {
    start: Instant,
    from: (u32, u32),
    to: (u32, u32),
    duration: Duration,
}

#[derive(Default)]
pub(super) struct State {
    pub(super) id: Option<SurfaceId>,
    size: (u32, u32),
    target: (u32, u32),
    radius: u32,
    keyboard: bool,
    expanded: bool,
    left_at: Option<Instant>,
    opening: Option<Instant>,
    closing: Option<Instant>,
    motion: Option<Motion>,
    collapse_gen: u64,
    idle_armed: bool,
    seek: Option<f32>,
    selected: Option<LiveKind>,
    alerts: LiveAlerts,
    sender: Option<mpsc::Sender<Command>>,
    draft: String,
    reply_open: bool,
    sending: bool,
}

#[derive(Debug, Clone)]
pub(super) enum Action {
    Event(Event),
    Expand,
    Frame,
    Hover(SurfaceId, bool),
    Seek(f32),
    SeekEnd,
    Collapse(SurfaceId),
    Cycle(bool),
    Run(Command),
    Draft(String),
    Reply(bool),
    Send(String, String),
    Idle(SurfaceId, u64),
}

fn stamp(seconds: u64) -> String {
    if seconds >= 3600 {
        format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    } else {
        format!("{:02}:{:02}", seconds / 60, seconds % 60)
    }
}

fn short(text: &str, limit: usize) -> String {
    let mut chars = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some((idx, _)) = chars.char_indices().nth(limit) {
        chars.truncate(idx);
        chars.push('…');
    }
    chars
}

fn text_width(text: &str, size: f32) -> f32 {
    text.chars()
        .map(|c| {
            if c.is_whitespace() {
                size * 0.28
            } else if c.is_ascii() {
                size * 0.56
            } else {
                size
            }
        })
        .sum()
}

fn wrapped_lines(text: &str, columns: usize, cap: usize) -> u32 {
    if text.trim().is_empty() {
        return 0;
    }
    let chars = text.chars().count();
    (chars.div_ceil(columns).clamp(1, cap)) as u32
}

fn message_heading(m: &crate::live_alerts::MessageAlert) -> &str {
    let title = m.title.trim();
    if !title.is_empty() {
        title
    } else if !m.app_name.trim().is_empty() {
        m.app_name.trim()
    } else {
        "Notification"
    }
}

fn message_body(m: &crate::live_alerts::MessageAlert) -> &str {
    m.text.trim()
}

fn compact_label(kind: LiveKind, alerts: &LiveAlerts) -> String {
    match kind {
        LiveKind::Message => alerts
            .message
            .as_ref()
            .map(|m| short(message_heading(m), 20))
            .unwrap_or_default(),
        LiveKind::Media => alerts
            .media
            .as_ref()
            .map(|m| {
                let title = if m.title.trim().is_empty() {
                    &m.identity
                } else {
                    &m.title
                };
                short(title, 22)
            })
            .unwrap_or_default(),
        LiveKind::Timer => alerts
            .timer
            .as_ref()
            .map(|t| stamp(t.remaining().as_secs_f64().ceil() as u64))
            .unwrap_or_default(),
        LiveKind::Transfer => alerts
            .transfer
            .as_ref()
            .map(|t| format!("{}%", t.percent))
            .unwrap_or_default(),
        LiveKind::Pairing => "Pair device?".into(),
    }
}

fn compact_badge(kind: LiveKind, alerts: &LiveAlerts) -> Option<String> {
    if kind == LiveKind::Message && alerts.message_count > 1 {
        Some(format!("+{}", alerts.message_count - 1))
    } else if kind != LiveKind::Message && alerts.kinds().len() > 1 {
        Some(format!("+{}", alerts.kinds().len() - 1))
    } else {
        None
    }
}

fn compact_width(kind: LiveKind, alerts: &LiveAlerts) -> u32 {
    let label = compact_label(kind, alerts);
    let badge = compact_badge(kind, alerts);
    let (leading, trailing, gaps, label_size) = match kind {
        LiveKind::Message => (23.0, 0.0, 1.0, 13.0),
        LiveKind::Media => (24.0, 17.0, 2.0, 13.0),
        LiveKind::Timer => (20.0, 0.0, 1.0, 14.0),
        LiveKind::Transfer => (22.0, 0.0, 1.0, 13.0),
        LiveKind::Pairing => (20.0, 0.0, 1.0, 13.0),
    };
    let mut width =
        24.0 + leading + trailing + gaps * 9.0 + text_width(&label, label_size);
    if let Some(badge) = badge {
        width += 9.0 + 14.0 + text_width(&badge, 11.0);
    }
    (width.ceil() as u32 + 2).clamp(96, 300)
}

fn expanded_height(kind: LiveKind, alerts: &LiveAlerts, reply_open: bool) -> u32 {
    match kind {
        LiveKind::Message => {
            let Some(m) = alerts.message.as_ref() else {
                return 160;
            };
            let heading_lines = wrapped_lines(message_heading(m), 34, 2);
            let body_lines = wrapped_lines(message_body(m), 48, 5);
            let mut height = 40 + 40 + 17 + heading_lines * 25;
            if body_lines > 0 {
                height += 5 + body_lines * 20;
            }
            if reply_open && !m.reply_id.is_empty() {
                height += 14 + 43;
            } else {
                let buttons = usize::from(!m.reply_id.is_empty()) + m.actions.len().min(3);
                if buttons > 0 {
                    let rows = if buttons > 3 { 2 } else { 1 };
                    height += 17 + rows * 34 + (rows - 1) * 7;
                }
            }
            height.max(154)
        }
        LiveKind::Media => 178,
        LiveKind::Timer => 100,
        LiveKind::Transfer => 124,
        LiveKind::Pairing => 132,
    }
}

fn ease_out(p: f32) -> f32 {
    1.0 - (1.0 - p).powi(3)
}

fn ease_in_out(p: f32) -> f32 {
    p * p * (3.0 - 2.0 * p)
}

fn mix(from: (u32, u32), to: (u32, u32), t: f32) -> (u32, u32) {
    let w = from.0 as f32 + (to.0 as f32 - from.0 as f32) * t;
    let h = from.1 as f32 + (to.1 as f32 - from.1 as f32) * t;
    (w.round() as u32, h.round() as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn countdown_and_unicode_labels() {
        assert_eq!(stamp(59), "00:59");
        assert_eq!(stamp(3601), "1:00:01");
        assert_eq!(short("  東京\n駅 ", 2), "東京…");
        assert_eq!(short("  東京\n駅 ", 4), "東京 駅");
    }

    #[test]
    fn hover_holds_open_and_idle_collapse_waits_two_seconds() {
        let start = Instant::now();
        let mut state = State {
            expanded: true,
            ..State::default()
        };
        state.hover(true, start + Duration::from_secs(11));
        assert!(state.left_at.is_none());
        state.hover(false, start + Duration::from_secs(12));
        assert!(!state.idle_due(start + Duration::from_millis(13_999)));
        assert!(state.idle_due(start + Duration::from_secs(14)));
        state.collapse(start + Duration::from_secs(14));
        assert!(state.closing.is_some());
        state.tick(start + Duration::from_secs(14) + CLOSE);
        assert!(!state.expanded);
    }

    #[test]
    fn editing_and_seek_hold_the_card_open() {
        let start = Instant::now();
        let mut state = State {
            expanded: true,
            left_at: Some(start),
            draft: "reply".into(),
            ..State::default()
        };
        assert!(!state.idle_due(start + IDLE));
        state.draft.clear();
        assert!(state.idle_due(start + IDLE));
        state.seek = Some(0.5);
        assert!(!state.idle_due(start + IDLE));
        state.seek = None;
        assert!(state.idle_due(start + IDLE));
    }

    #[test]
    fn corner_radius_never_exceeds_surface_dimensions() {
        assert_eq!(clamped_radius(EXPANDED_RADIUS, (396, 178)), 28);
        assert_eq!(clamped_radius(EXPANDED_RADIUS, (396, 48)), 24);
        assert_eq!(clamped_radius(EXPANDED_RADIUS, (120, 36)), 18);
        assert_eq!(clamped_radius(COMPACT_RADIUS, (120, 38)), 19);
        assert_eq!(clamped_radius(EXPANDED_RADIUS, (396, 0)), 0);
    }

    #[test]
    fn island_input_region_is_centered_inside_fixed_surface() {
        let compact = island_rect((150, 38));
        assert_eq!(compact.x, (SURFACE_WIDTH as f32 - 150.0) / 2.0);
        assert_eq!(compact.y, 0.0);
        assert_eq!((compact.width, compact.height), (150.0, 38.0));
        let expanded = island_rect((SURFACE_WIDTH, 178));
        assert_eq!(expanded.x, 0.0);
        assert_eq!((expanded.width, expanded.height), (SURFACE_WIDTH as f32, 178.0));
    }

    #[test]
    fn blur_region_follows_rounded_island() {
        let island = island_rect((SURFACE_WIDTH, 178));
        let region = rounded_rect_region(island, EXPANDED_RADIUS);
        assert_eq!(region.len(), EXPANDED_RADIUS as usize * 2 + 1);
        for rect in &region {
            assert!(rect.x >= island.x - 0.01);
            assert!(rect.y >= island.y - 0.01);
            assert!(rect.x + rect.width <= island.x + island.width + 0.01);
            assert!(rect.y + rect.height <= island.y + island.height + 0.01);
        }
        let top = region.first().unwrap();
        assert!(top.x > island.x);
        assert!(top.width < island.width);
        let middle = &region[EXPANDED_RADIUS as usize];
        assert_eq!((middle.x, middle.width, middle.height), (island.x, island.width, 178.0 - 56.0));
        let compact = rounded_rect_region(island_rect((150, 38)), COMPACT_RADIUS);
        assert!(compact.iter().all(|r| r.x >= 123.0 && r.x + r.width <= 273.0));
        assert_eq!(rounded_rect_region(island, 0).len(), 1);
    }

    #[test]
    fn file_sizes_are_human_readable() {
        assert_eq!(file_size(512), "512 B");
        assert_eq!(file_size(2048), "2 KB");
        assert_eq!(file_size(5 * 1024 * 1024), "5.0 MB");
    }
}

impl CosmicNotifications {
    pub(super) fn live_offset(&self) -> i32 {
        self.live.id.map_or(0, |_| self.live.size.1 as i32 + 5)
    }

    pub(super) fn update_live(&mut self, action: Action) -> Task<Message> {
        let old_offset = self.live_offset();
        let live = &mut self.live;
        let now = Instant::now();
        match action {
            Action::Event(Event::Ready(tx)) => live.sender = Some(tx),
            Action::Event(Event::ReplyResult(id, ok)) => {
                if live
                    .alerts
                    .message
                    .as_ref()
                    .is_some_and(|m| m.reply_id == id)
                {
                    live.sending = false;
                    if ok {
                        live.draft.clear();
                        live.reply_open = false;
                    }
                }
            }
            Action::Event(Event::Snapshot(alerts)) => {
                if live.seek.is_some()
                    && live
                        .alerts
                        .media
                        .as_ref()
                        .map(|m| (&m.player, &m.track_id, &m.title))
                        != alerts
                            .media
                            .as_ref()
                            .map(|m| (&m.player, &m.track_id, &m.title))
                {
                    live.seek = None;
                }
                if live
                    .alerts
                    .message
                    .as_ref()
                    .map(|m| (&m.device_id, &m.notif_id, &m.reply_id))
                    != alerts
                        .message
                        .as_ref()
                        .map(|m| (&m.device_id, &m.notif_id, &m.reply_id))
                {
                    live.draft.clear();
                    live.reply_open = false;
                    live.sending = false;
                }
                let kinds = alerts.kinds();
                live.selected = kinds
                    .iter()
                    .rev()
                    .copied()
                    .find(|k| !live.alerts.has(*k))
                    .or(live.selected.filter(|k| alerts.has(*k)))
                    .or(kinds.first().copied());
                live.alerts = alerts;
            }
            Action::Frame => live.tick(now),
            Action::Hover(id, inside) if live.id == Some(id) && live.expanded => {
                live.hover(inside, now);
            }
            Action::Hover(..) => {}
            Action::Expand => {
                if !live.expanded && live.closing.is_none() {
                    live.left_at = None;
                    live.opening = Some(now);
                    live.expanded = true;
                    live.idle_armed = false;
                    live.collapse_gen = live.collapse_gen.wrapping_add(1);
                }
            }
            Action::Seek(pos) => {
                live.seek = Some(pos);
            }
            Action::SeekEnd => {
                if let Some(p) = live.seek.take()
                    && let Some(m) = &live.alerts.media
                {
                    live.run(Command::MediaSeek {
                        player: m.player.clone(),
                        track_id: m.track_id.clone(),
                        position_us: (p as f64 * m.length_us as f64) as i64,
                    });
                }
            }
            Action::Collapse(id) if Some(id) == live.id => live.collapse(now),
            Action::Collapse(_) => {}
            Action::Cycle(forward) => {
                let kinds = live.alerts.kinds();
                if let Some(i) = kinds.iter().position(|k| Some(*k) == live.selected) {
                    let step = if forward { 1 } else { kinds.len() - 1 };
                    live.selected = Some(kinds[(i + step) % kinds.len()]);
                }
            }
            Action::Draft(value) => {
                if !live.sending {
                    live.draft = value;
                }
            }
            Action::Reply(open) => {
                if live
                    .alerts
                    .message
                    .as_ref()
                    .is_some_and(|m| !m.reply_id.is_empty())
                {
                    live.reply_open = open;
                    if !open {
                        live.draft.clear();
                    }
                } else {
                    live.reply_open = false;
                }
            }
            Action::Send(device_id, notif_id) => {
                if let Some(m) = &live.alerts.message
                    && m.device_id == device_id
                    && m.notif_id == notif_id
                    && !live.sending
                    && !live.draft.trim().is_empty()
                {
                    live.sending = live.run(Command::MessageReply {
                        device_id,
                        notif_id,
                        reply_id: m.reply_id.clone(),
                        text: live.draft.trim().to_owned(),
                    });
                }
            }
            Action::Run(cmd) => {
                live.run(cmd);
            }
            Action::Idle(id, generation) => {
                if live.id == Some(id)
                    && live.collapse_gen == generation
                    && live.idle_armed
                {
                    live.idle_armed = false;
                    if live.expanded && live.idle_due(now) {
                        live.collapse(now);
                    }
                }
            }
        }
        let idle = live.arm_collapse(now);
        let surface = self.sync_live();
        let mut tasks = vec![surface, idle];
        if old_offset != self.live_offset() {
            tasks.push(self.sync_popup_margins());
        }
        Task::batch(tasks)
    }

    pub(super) fn sync_live(&mut self) -> Task<Message> {
        let allowed = self.popup_allowed();
        let live = &mut self.live;
        if !allowed || live.alerts.is_empty() {
            live.expanded = false;
            live.closing = None;
            live.opening = None;
            live.motion = None;
            live.target = (0, 0);
            live.size = (0, 0);
            live.radius = 0;
            live.keyboard = false;
            live.seek = None;
            live.reply_open = false;
            live.left_at = None;
            live.idle_armed = false;
            live.collapse_gen = live.collapse_gen.wrapping_add(1);
            return live
                .id
                .take()
                .map(destroy_layer_surface)
                .unwrap_or_else(Task::none);
        }
        let target = live.desired_size();
        let desired_radius = if live.expanded {
            EXPANDED_RADIUS
        } else {
            COMPACT_RADIUS
        };
        let now = Instant::now();
        let keyboard = live.expanded;
        if let Some(id) = live.id {
            let mut tasks = Vec::new();
            if live.target != target {
                let current = live.current_size(now);
                live.motion = (current != target).then_some(Motion {
                    start: now,
                    from: current,
                    to: target,
                    duration: if live.closing.is_some() { CLOSE } else { OPEN },
                });
                live.target = target;
            }
            let size = live.current_size(now);
            let radius = clamped_radius(desired_radius, size);
            let size_changed = size != live.size;
            let radius_changed = radius != live.radius;
            let animating =
                live.opening.is_some() || live.closing.is_some() || live.motion.is_some();
            if size_changed {
                live.size = size;
                // The layer surface is fixed; keep its clickable region on the
                // visible island so transparent space passes input through.
                tasks.push(set_input_zone(id, Some(vec![island_rect(size)])));
            }
            // The compositor rejects radii larger than half the live surface.
            // Clamp every frame and resend alongside each size step.
            if size_changed || radius_changed {
                live.radius = radius;
                tasks.push(corner_radius(id, Some(corner_radius_for(radius))).discard());
            }
            // libcosmic auto-enables full-surface blur for untracked layer
            // surfaces. Keep the blur region on the visible island instead, and
            // resend it while animating so it wins over the initial configure.
            if size_changed || radius_changed || animating {
                if let Some(region) = live_blur_region(size, radius) {
                    tasks.push(blur(id, Some(region)).discard());
                }
            }
            if keyboard != live.keyboard {
                live.keyboard = keyboard;
                tasks.push(set_keyboard_interactivity(
                    id,
                    if keyboard {
                        KeyboardInteractivity::OnDemand
                    } else {
                        KeyboardInteractivity::None
                    },
                ));
            }
            return Task::batch(tasks);
        }
        let id = SurfaceId::unique();
        let radius = clamped_radius(desired_radius, target);
        live.size = target;
        live.target = target;
        live.motion = None;
        live.radius = radius;
        live.keyboard = keyboard;
        live.id = Some(id);
        live.opening = Some(now);
        let create = get_layer_surface(SctkLayerSurfaceSettings {
            id,
            layer: Layer::Top,
            anchor: Anchor::TOP,
            exclusive_zone: 0,
            keyboard_interactivity: if keyboard {
                KeyboardInteractivity::OnDemand
            } else {
                KeyboardInteractivity::None
            },
            namespace: "cosmic-live-alerts".into(),
            margin: IcedMargin {
                top: 5,
                left: 0,
                right: 0,
                bottom: 0,
            },
            input_zone: Some(vec![island_rect(target)]),
            size: Some((Some(SURFACE_WIDTH), Some(SURFACE_HEIGHT))),
            output: IcedOutput::Active,
            size_limits: Limits::NONE
                .max_width(WIDTH)
                .max_height(SURFACE_HEIGHT as f32),
            ..Default::default()
        });
        let mut tasks = vec![
            create,
            corner_radius(id, Some(corner_radius_for(radius))).discard(),
        ];
        if let Some(region) = live_blur_region(target, radius) {
            tasks.push(blur(id, Some(region)).discard());
        }
        Task::batch(tasks)
    }

    /// Re-apply the live surface's overlay regions after the compositor opens
    /// or configures it (libcosmic applies a full-surface blur on open).
    pub(super) fn refresh_live_overlay(&self) -> Task<Message> {
        let Some(id) = self.live.id else {
            return Task::none();
        };
        live_blur_region(self.live.size, self.live.radius)
            .map(|region| blur(id, Some(region)).discard())
            .unwrap_or_else(Task::none)
    }
}

fn corner_radius_for(radius: u32) -> CornerRadius {
    CornerRadius {
        top_left: radius,
        top_right: radius,
        bottom_right: radius,
        bottom_left: radius,
    }
}

fn panel_style(radius: f32, expanded: bool) -> cosmic::theme::Container<'static> {
    let radius = radius as u16;
    cosmic::theme::Container::custom(move |theme| {
        // Follow COSMIC's frosted system-interface material: translucent
        // when frosted glass is enabled, opaque otherwise, with the theme's
        // configured blur strength already baked into the alpha.
        let surface = theme.cosmic().background(theme.transparent);
        let base = Color::from(surface.base);
        let on = Color::from(surface.on);
        iced_container::Style {
            background: Some(Background::Color(base)),
            border: Border {
                width: 1.,
                color: alpha(on, if expanded { 0.14 } else { 0.18 }),
                radius: (radius as f32).into(),
            },
            shadow: Shadow {
                color: alpha(Color::BLACK, if expanded { 0.32 } else { 0.22 }),
                offset: Vector::new(0., if expanded { 8. } else { 3. }),
                blur_radius: if expanded { 24. } else { 10. },
            },
            icon_color: Some(on),
            text_color: Some(on),
            ..Default::default()
        }
    })
}

fn glyph_tile(
    name: &'static str,
    kind: LiveKind,
    size: f32,
    palette: Palette,
) -> Element<'static, Message> {
    let tint = palette.tint(kind);
    iced_container(icon::from_name(name).size((size * 0.56) as u16).symbolic(true))
        .center(size)
        .class(cosmic::theme::Container::custom(move |_| {
            iced_container::Style {
                background: Some(Background::Color(alpha(tint, 0.15))),
                border: Border {
                    width: 1.,
                    color: alpha(tint, 0.16),
                    radius: (size * 0.3).into(),
                },
                icon_color: Some(tint),
                ..Default::default()
            }
        }))
        .into()
}

fn message_icon(
    m: &crate::live_alerts::MessageAlert,
    size: f32,
    palette: Palette,
) -> Element<'_, Message> {
    if let Some(path) = &m.icon_path {
        return iced::widget::image(path.clone())
            .width(size)
            .height(size)
            .content_fit(iced::ContentFit::Cover)
            .border_radius(size * 0.25)
            .into();
    }
    let initial = m
        .app_name
        .chars()
        .find(|c| c.is_alphanumeric())
        .unwrap_or('•')
        .to_uppercase()
        .to_string();
    iced_container(label_font(
        initial,
        size * 0.5,
        palette.inverse,
        cosmic::font::semibold(),
    ))
    .center(size)
    .class(cosmic::theme::Container::custom(move |_| iced_container::Style {
        background: Some(Background::Color(palette.on)),
        border: Border {
            radius: (size * 0.28).into(),
            ..Default::default()
        },
        ..Default::default()
    }))
    .into()
}

fn run(cmd: Command) -> Message {
    Message::Live(Action::Run(cmd))
}

fn circle_button(
    name: &'static str,
    title: &'static str,
    action: Option<Message>,
    size: f32,
    primary: bool,
    subtle: bool,
    palette: Palette,
) -> Element<'static, Message> {
    let active = if primary {
        palette.on
    } else if subtle {
        Color::TRANSPARENT
    } else {
        palette.control
    };
    let hovered = if primary {
        alpha(palette.on, 0.88)
    } else if subtle {
        alpha(palette.on, 0.10)
    } else {
        palette.control_hover
    };
    let pressed = if primary {
        alpha(palette.on, 0.78)
    } else if subtle {
        alpha(palette.on, 0.18)
    } else {
        palette.control_pressed
    };
    let icon_color = if primary {
        palette.inverse
    } else {
        alpha(palette.on, 0.92)
    };
    let style = move |background: Color, foreground: Color| button::Style {
        background: Some(Background::Color(background)),
        icon_color: Some(foreground),
        text_color: Some(foreground),
        border_radius: (size / 2.).into(),
        ..button::Style::new()
    };
    button::custom(
        iced_container(
            icon::from_name(name)
                .size((size * 0.56) as u16)
                .symbolic(true),
        )
        .center(size),
    )
    .name(title)
    .padding(0)
    .on_press_maybe(action)
    .class(cosmic::theme::Button::Custom {
        active: Box::new(move |_, _| style(active, icon_color)),
        hovered: Box::new(move |_, _| style(hovered, icon_color)),
        pressed: Box::new(move |_, _| style(pressed, icon_color)),
        disabled: Box::new(move |_| style(alpha(active, 0.35), alpha(icon_color, 0.35))),
    })
    .into()
}

fn action_button<'a>(
    value: impl Into<Cow<'a, str>> + 'a,
    primary: bool,
    icon: Option<&'static str>,
    action: Option<Message>,
    palette: Palette,
) -> Element<'a, Message> {
    let (active, hovered, pressed, foreground) = if primary {
        (
            palette.accent,
            palette.accent_hover,
            palette.accent_pressed,
            palette.on_accent,
        )
    } else {
        (
            palette.control,
            palette.control_hover,
            palette.control_pressed,
            palette.on,
        )
    };
    let mut content = row![].spacing(6).align_y(Alignment::Center);
    if let Some(name) = icon {
        content = content.push(icon::from_name(name).size(16).symbolic(true));
    }
    content = content.push(label_font(
        value,
        13.,
        foreground,
        cosmic::font::semibold(),
    ));
    let style = move |background: Color, text_color: Color| button::Style {
        background: Some(Background::Color(background)),
        icon_color: Some(text_color),
        text_color: Some(text_color),
        border_radius: 20.0.into(),
        ..button::Style::new()
    };
    button::custom(content)
        .padding([8, 13])
        .on_press_maybe(action)
        .class(cosmic::theme::Button::Custom {
            active: Box::new(move |_, _| style(active, foreground)),
            hovered: Box::new(move |_, _| style(hovered, foreground)),
            pressed: Box::new(move |_, _| style(pressed, foreground)),
            disabled: Box::new(move |_| style(alpha(active, 0.35), alpha(foreground, 0.45))),
        })
        .into()
}

fn pager_control(
    position: usize,
    total: usize,
    previous: Message,
    next: Message,
    palette: Palette,
) -> Element<'static, Message> {
    let background = palette.subtle;
    iced_container(
        row![
            circle_button(
                "go-previous-symbolic",
                "Previous",
                Some(previous),
                27.,
                false,
                true,
                palette
            ),
            label(
                format!("{} / {}", position + 1, total),
                12.,
                alpha(palette.on, 0.72),
            ),
            circle_button("go-next-symbolic", "Next", Some(next), 27., false, true, palette)
        ]
        .spacing(1)
        .align_y(Alignment::Center),
    )
    .padding([0, 2])
    .class(cosmic::theme::Container::custom(move |_| iced_container::Style {
        background: Some(Background::Color(background)),
        border: Border {
            radius: 16.0.into(),
            ..Default::default()
        },
        ..Default::default()
    }))
    .into()
}

fn card_header<'a>(
    left: Element<'a, Message>,
    title: String,
    subtitle: String,
    controls: Vec<Element<'a, Message>>,
    palette: Palette,
) -> Element<'a, Message> {
    let mut row = row![
        left,
        column![
            label_font(title, 15., palette.on, cosmic::font::semibold()),
            label(subtitle, 13., palette.muted)
        ]
        .spacing(2)
        .width(Length::Fill)
    ]
    .spacing(12)
    .align_y(Alignment::Center);
    for control in controls {
        row = row.push(control);
    }
    row.into()
}

fn paragraph<'a>(
    value: impl Into<Cow<'a, str>> + 'a,
    size: f32,
    color: Color,
    font: cosmic::font::Font,
    lines: usize,
) -> Element<'a, Message> {
    text::text(value)
        .size(size)
        .font(font)
        .line_height(1.38)
        .width(Length::Fill)
        .wrapping(Wrapping::Word)
        .ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(lines)))
        .class(cosmic::theme::Text::Color(color))
        .into()
}

fn cover(m: &MediaAlert, size: f32, palette: Palette) -> Element<'static, Message> {
    if let Some(path) = &m.artwork {
        return iced::widget::image(path.clone())
            .width(size)
            .height(size)
            .content_fit(iced::ContentFit::Cover)
            .border_radius(size * 0.24)
            .into();
    }
    let monogram = m
        .identity
        .chars()
        .next()
        .unwrap_or('♪')
        .to_uppercase()
        .to_string();
    iced_container(label_font(
        monogram,
        size * 0.54,
        palette.on_accent,
        cosmic::font::semibold(),
    ))
    .center(size)
    .class(cosmic::theme::Container::custom(move |_| iced_container::Style {
        background: Some(Background::Color(palette.accent)),
        border: Border {
            radius: (size * 0.24).into(),
            ..Default::default()
        },
        ..Default::default()
    }))
    .into()
}

fn rail(theme: &cosmic::Theme) -> slider::Style {
    let palette = Palette::from_theme(theme);
    slider::Style {
        rail: slider::Rail {
            backgrounds: (palette.accent.into(), alpha(palette.on, 0.18).into()),
            width: 5.,
            border: Border {
                radius: 3.0.into(),
                ..Default::default()
            },
        },
        handle: slider::Handle {
            shape: slider::HandleShape::Circle { radius: 5. },
            background: palette.on.into(),
            border_width: 0.,
            border_color: Color::TRANSPARENT,
        },
        breakpoint: slider::Breakpoint {
            color: Color::TRANSPARENT,
        },
    }
}

impl State {
    fn compact_size(&self) -> (u32, u32) {
        let width = self
            .selected
            .map_or(120, |kind| compact_width(kind, &self.alerts));
        (width, COMPACT_HEIGHT)
    }

    fn expanded_size(&self) -> (u32, u32) {
        let height = self
            .selected
            .map_or(160, |kind| {
                expanded_height(kind, &self.alerts, self.reply_open)
            })
            .min(640);
        (WIDTH as u32, height)
    }

    fn desired_size(&self) -> (u32, u32) {
        if !self.expanded || self.closing.is_some() {
            self.compact_size()
        } else {
            self.expanded_size()
        }
    }

    fn current_size(&self, now: Instant) -> (u32, u32) {
        let Some(motion) = self.motion else {
            return self.target;
        };
        let p = (now.duration_since(motion.start).as_secs_f32()
            / motion.duration.as_secs_f32())
        .clamp(0.0, 1.0);
        let t = if self.closing.is_some() {
            ease_in_out(p)
        } else {
            ease_out(p)
        };
        if p >= 1.0 {
            motion.to
        } else {
            mix(motion.from, motion.to, t)
        }
    }

    pub(super) fn frames(&self) -> Subscription<Message> {
        if self.id.is_none() {
            return Subscription::none();
        }
        if self.opening.is_none() && self.closing.is_none() && self.motion.is_none() {
            return Subscription::none();
        }
        iced::window::frames().map(|_| Message::Live(Action::Frame))
    }

    fn hover(&mut self, inside: bool, now: Instant) {
        self.left_at = if inside { None } else { Some(now) };
    }

    fn idle_due(&self, now: Instant) -> bool {
        self.expanded
            && self.seek.is_none()
            && self.draft.trim().is_empty()
            && !self.sending
            && self
                .left_at
                .is_some_and(|left| now.duration_since(left) >= IDLE)
    }

    fn arm_collapse(&mut self, now: Instant) -> Task<Message> {
        let Some(id) = self.id else { return Task::none() };
        let eligible = self.expanded
            && self.closing.is_none()
            && self.left_at.is_some()
            && self.seek.is_none()
            && self.draft.trim().is_empty()
            && !self.sending;
        if !eligible {
            if self.idle_armed {
                self.idle_armed = false;
                self.collapse_gen = self.collapse_gen.wrapping_add(1);
            }
            return Task::none();
        }
        if self.idle_armed {
            return Task::none();
        }
        self.idle_armed = true;
        self.collapse_gen = self.collapse_gen.wrapping_add(1);
        let generation = self.collapse_gen;
        let wait = self
            .left_at
            .map(|left| now.duration_since(left))
            .map_or(IDLE, |elapsed| IDLE.saturating_sub(elapsed));
        Task::perform(tokio::time::sleep(wait), move |_| {
            cosmic::action::app(Message::Live(Action::Idle(id, generation)))
        })
    }

    fn collapse(&mut self, now: Instant) {
        if self.expanded && self.closing.is_none() {
            self.opening = None;
            self.closing = Some(now);
            self.left_at = None;
            self.idle_armed = false;
            self.collapse_gen = self.collapse_gen.wrapping_add(1);
        }
    }

    fn tick(&mut self, now: Instant) {
        if self.opening.is_some_and(|t| now.duration_since(t) >= OPEN) {
            self.opening = None;
        }
        if let Some(t) = self.closing
            && now.duration_since(t) >= CLOSE
        {
            self.expanded = false;
            self.closing = None;
            self.seek = None;
            self.opening = Some(now);
            self.motion = None;
        }
        if let Some(motion) = self.motion
            && now.duration_since(motion.start) >= motion.duration
        {
            self.motion = None;
        }
    }

    fn animate<'a>(&self, content: Element<'a, Message>) -> Element<'a, Message> {
        let (scale, shift) = if self.closing.is_some() {
            let p = self
                .closing
                .map(|t| t.elapsed().as_secs_f32() / CLOSE.as_secs_f32())
                .unwrap_or(1.)
                .min(1.);
            (1. - 0.03 * p, 0.0)
        } else if let Some(start) = self.opening {
            let p = (1. - start.elapsed().as_secs_f32() / OPEN.as_secs_f32())
                .max(0.)
                .powi(3);
            if self.expanded {
                (1. - 0.03 * p, -4. * p)
            } else {
                (1. - 0.06 * p, 4. * p)
            }
        } else {
            return content;
        };
        let inner = iced::widget::themer(Some(cosmic::theme::active()), content);
        let float = iced::widget::float::<Message, iced::Theme, cosmic::Renderer>(inner)
            .scale(scale)
            .translate(move |_, _| Vector::new(0., shift));
        iced::widget::themer(Some(iced::Theme::Dark), float).into()
    }

    fn run(&self, cmd: Command) -> bool {
        let Some(tx) = &self.sender else { return false };
        tx.try_send(cmd)
            .map_err(|err| tracing::warn!("Live alert command unavailable: {err}"))
            .is_ok()
    }

    fn collapse_action(&self) -> Option<Message> {
        self.id
            .map(|id| Message::Live(Action::Collapse(id)))
    }

    fn pager(&self, kind: LiveKind, palette: Palette) -> Option<Element<'_, Message>> {
        if kind == LiveKind::Message && self.reply_open {
            return None;
        }
        if kind == LiveKind::Message && self.alerts.message_count > 1 {
            return Some(pager_control(
                self.alerts.message_index,
                self.alerts.message_count,
                run(Command::PreviousMessage),
                run(Command::NextMessage),
                palette,
            ));
        }
        let kinds = self.alerts.kinds();
        if kinds.len() > 1 {
            let position = kinds.iter().position(|k| *k == kind).unwrap_or(0);
            return Some(pager_control(
                position,
                kinds.len(),
                Message::Live(Action::Cycle(false)),
                Message::Live(Action::Cycle(true)),
                palette,
            ));
        }
        None
    }

    fn message_controls(
        &self,
        m: &crate::live_alerts::MessageAlert,
        palette: Palette,
    ) -> Vec<Element<'_, Message>> {
        let mut controls = Vec::new();
        if let Some(pager) = self.pager(LiveKind::Message, palette) {
            controls.push(pager);
        }
        if m.dismissable {
            let dismiss = run(Command::PhoneAction {
                device_id: m.device_id.clone(),
                notif_id: m.notif_id.clone(),
                internal_id: m.internal_id.clone(),
                action: None,
            });
            controls.push(circle_button(
                "window-close-symbolic",
                "Dismiss",
                Some(dismiss),
                30.,
                false,
                false,
                palette,
            ));
        }
        controls.push(circle_button(
            "pan-up-symbolic",
            "Collapse",
            self.collapse_action(),
            30.,
            false,
            false,
            palette,
        ));
        controls
    }

    pub(super) fn view(&self) -> Element<'_, Message> {
        let Some(kind) = self.selected else {
            return space::horizontal().into();
        };
        let theme = cosmic::theme::active();
        let palette = Palette::from_theme(&theme);
        let content: Element<'_, Message> = if !self.expanded {
            self.compact(kind, palette)
        } else {
            self.card(kind, palette)
        };
        // Lay the card out at its full target size and let the shrinking
        // surface clip it. Re-laying out the content at every animation frame
        // squashes text and controls.
        let (fixed_width, fixed_height) = if self.expanded {
            self.expanded_size()
        } else {
            self.compact_size()
        };
        let animated = self.animate(content);
        let stage = FixedStage::new(animated, (fixed_width, fixed_height));
        let desired_radius = if self.expanded {
            EXPANDED_RADIUS
        } else {
            COMPACT_RADIUS
        };
        let radius = if self.radius > 0 {
            self.radius
        } else {
            desired_radius
        };
        let (width, height) = self.size;
        let panel = iced_container(stage)
            .width(Length::Fixed(width as f32))
            .height(Length::Fixed(height as f32))
            .clip(true)
            .class(panel_style(radius as f32, self.expanded));
        let panel = iced_container(panel)
            .width(Length::Fixed(SURFACE_WIDTH as f32))
            .height(Length::Fixed(SURFACE_HEIGHT as f32))
            .align_x(Alignment::Center)
            .align_y(Alignment::Start);
        let area = if !self.expanded {
            mouse_area(panel)
                .on_press(Message::Live(Action::Expand))
                .interaction(iced::mouse::Interaction::Pointer)
                .on_scroll(|delta| {
                    let y = match delta {
                        iced::mouse::ScrollDelta::Lines { y, .. }
                        | iced::mouse::ScrollDelta::Pixels { y, .. } => y,
                    };
                    Message::Live(Action::Cycle(y < 0.))
                })
        } else {
            mouse_area(panel).on_scroll(|delta| {
                let y = match delta {
                    iced::mouse::ScrollDelta::Lines { y, .. }
                    | iced::mouse::ScrollDelta::Pixels { y, .. } => y,
                };
                Message::Live(Action::Cycle(y < 0.))
            })
        };
        area.into()
    }

    fn compact(&self, kind: LiveKind, palette: Palette) -> Element<'_, Message> {
        let a = &self.alerts;
        let label = compact_label(kind, a);
        let badge = compact_badge(kind, a);
        let mut row = row![].spacing(9).align_y(Alignment::Center);
        match kind {
            LiveKind::Message => {
                if let Some(m) = a.message.as_ref() {
                    row = row.push(message_icon(m, 23., palette));
                }
                row = row.push(label_font(
                    label,
                    13.,
                    palette.on,
                    cosmic::font::semibold(),
                ));
            }
            LiveKind::Media => {
                if let Some(m) = a.media.as_ref() {
                    row = row.push(cover(m, 24., palette));
                }
                row = row.push(label_font(
                    label,
                    13.,
                    palette.on,
                    cosmic::font::semibold(),
                ));
                row = row.push(icon::from_name("audio-x-generic-symbolic").size(17).symbolic(true));
            }
            LiveKind::Timer => {
                row = row.push(icon::from_name("alarm-symbolic").size(20).symbolic(true));
                row = row.push(label_font(
                    label,
                    14.,
                    palette.tint(LiveKind::Timer),
                    cosmic::font::semibold(),
                ));
            }
            LiveKind::Transfer => {
                row = row.push(glyph_tile(kind.icon(), kind, 22., palette));
                row = row.push(label_font(
                    label,
                    13.,
                    palette.on,
                    cosmic::font::semibold(),
                ));
            }
            LiveKind::Pairing => {
                row = row.push(icon::from_name("phone-symbolic").size(20).symbolic(true));
                row = row.push(label_font(
                    label,
                    13.,
                    palette.on,
                    cosmic::font::semibold(),
                ));
            }
        }
        if let Some(badge) = badge {
            let foreground = alpha(palette.on, 0.86);
            let background = alpha(palette.on, 0.12);
            row = row.push(
                iced_container(label_font(
                    badge,
                    11.,
                    foreground,
                    cosmic::font::semibold(),
                ))
                .padding([3, 7])
                .class(cosmic::theme::Container::custom(move |_| iced_container::Style {
                    background: Some(Background::Color(background)),
                    border: Border {
                        radius: 14.0.into(),
                        ..Default::default()
                    },
                    ..Default::default()
                })),
            );
        }
        iced_container(row)
            .padding([0, 12])
            .height(Length::Fill)
            .width(Length::Fill)
            .align_y(Alignment::Center)
            .into()
    }

    fn card(&self, kind: LiveKind, palette: Palette) -> Element<'_, Message> {
        let a = &self.alerts;
        let on = palette.on;
        let gray = palette.muted;
        match kind {
            LiveKind::Message => {
                let m = a.message.as_ref().unwrap();
                let mut controls = self.message_controls(m, palette);
                let header = card_header(
                    message_icon(m, 36., palette),
                    short(&m.app_name, 24),
                    short(&m.device_name, 28),
                    std::mem::take(&mut controls),
                    palette,
                );
                let mut card = column![header]
                    .spacing(0)
                    .width(Length::Fill)
                    .padding([20, 20, 20, 20]);
                card = card.push(space::vertical().height(17));
                card = card.push(label_font(
                    short(message_heading(m), 80),
                    19.,
                    on,
                    cosmic::font::semibold(),
                ));
                let body = message_body(m);
                if !body.is_empty() {
                    card = card.push(space::vertical().height(5));
                    card = card.push(paragraph(
                        short(body, 180),
                        14.,
                        palette.soft,
                        cosmic::font::Font::default(),
                        5,
                    ));
                }
                if self.reply_open && !m.reply_id.is_empty() {
                    card = card.push(space::vertical().height(14));
                    let send = Message::Live(Action::Send(
                        m.device_id.clone(),
                        m.notif_id.clone(),
                    ));
                    let submit = send.clone();
                    let input = text_input(
                        format!(
                            "Reply to {}…",
                            message_heading(m).split_whitespace().next().unwrap_or("")
                        ),
                        &self.draft,
                    )
                    .on_input(|s| Message::Live(Action::Draft(s)))
                    .on_submit(move |_| submit.clone())
                    .padding([8, 0])
                    .size(14.0)
                    .width(Length::Fill)
                    .style(cosmic::theme::TextInput::Inline);
                    let can_send = !self.draft.trim().is_empty() && !self.sending;
                    let form = row![
                        input,
                        action_button(
                            "Cancel",
                            false,
                            None,
                            Some(Message::Live(Action::Reply(false))),
                            palette
                        ),
                        circle_button(
                            "mail-send-symbolic",
                            "Send",
                            can_send.then_some(send),
                            34.,
                            true,
                            false,
                            palette
                        ),
                    ]
                    .spacing(7)
                    .align_y(Alignment::Center);
                    let form_background = alpha(on, 0.07);
                    card = card.push(
                        iced_container(form)
                            .padding([4, 4, 4, 15])
                            .width(Length::Fill)
                            .class(cosmic::theme::Container::custom(move |_| {
                                iced_container::Style {
                                    background: Some(Background::Color(form_background)),
                                    border: Border {
                                        radius: 22.0.into(),
                                        ..Default::default()
                                    },
                                    ..Default::default()
                                }
                            })),
                    );
                } else {
                    let act = |action| {
                        run(Command::PhoneAction {
                            device_id: m.device_id.clone(),
                            notif_id: m.notif_id.clone(),
                            internal_id: m.internal_id.clone(),
                            action,
                        })
                    };
                    let mut actions = row![].spacing(7).align_y(Alignment::Center);
                    let mut any = false;
                    if !m.reply_id.is_empty() {
                        actions = actions.push(action_button(
                            "Reply",
                            true,
                            Some("mail-reply-all-symbolic"),
                            Some(Message::Live(Action::Reply(true))),
                            palette
                        ));
                        any = true;
                    }
                    for action in m.actions.iter().take(3) {
                        actions = actions.push(action_button(
                            short(action, 32),
                            false,
                            None,
                            Some(act(Some(action.clone()))),
                            palette
                        ));
                        any = true;
                    }
                    if any {
                        card = card.push(space::vertical().height(17));
                        card = card.push(actions.wrap());
                    }
                }
                card.into()
            }
            LiveKind::Timer => {
                let t = a.timer.as_ref().unwrap();
                let mut controls = Vec::new();
                if let Some(pager) = self.pager(kind, palette) {
                    controls.push(pager);
                }
                if let Some(unit_name) = &t.unit_name {
                    controls.push(action_button(
                        "Stop",
                        false,
                        None,
                        Some(run(Command::StopTimer {
                            unit_name: unit_name.clone(),
                        })),
                        palette
                    ));
                }
                controls.push(circle_button(
                    "pan-up-symbolic",
                    "Collapse",
                    self.collapse_action(),
                    30.,
                    false,
                    false,
                    palette
                ));
                let mut row = row![].spacing(12).align_y(Alignment::Center);
                row = row.push(glyph_tile(kind.icon(), kind, 42., palette));
                row = row.push(
                    column![
                        label_font(
                            stamp(t.remaining().as_secs_f64().ceil() as u64),
                            30.,
                            palette.tint(LiveKind::Timer),
                            cosmic::font::semibold()
                        ),
                        label(short(&t.description, 38), 12., gray)
                    ]
                    .spacing(1)
                    .width(Length::Fill),
                );
                for control in controls {
                    row = row.push(control);
                }
                iced_container(row)
                    .padding([20, 20, 20, 20])
                    .width(Length::Fill)
                    .into()
            }
            LiveKind::Media => {
                let m = a.media.as_ref().unwrap();
                let player = || m.player.clone();
                let mut controls = Vec::new();
                if let Some(pager) = self.pager(kind, palette) {
                    controls.push(pager);
                }
                controls.push(circle_button(
                    "pan-up-symbolic",
                    "Collapse",
                    self.collapse_action(),
                    30.,
                    false,
                    false,
                    palette,
                ));
                let source = m
                    .identity
                    .replace(" - ", " · ");
                let header = card_header(
                    cover(m, 52., palette),
                    short(
                        if m.title.is_empty() {
                            &m.identity
                        } else {
                            &m.title
                        },
                        28,
                    ),
                    short(&source, 38),
                    controls,
                    palette,
                );
                let mut card = column![header]
                    .spacing(0)
                    .width(Length::Fill)
                    .padding([20, 20, 20, 20]);
                if m.length_us > 0 {
                    card = card.push(space::vertical().height(14));
                    let pos = self.seek.unwrap_or(
                        (m.position_us as f64 / m.length_us as f64).clamp(0., 1.) as f32,
                    );
                    let bar: Element<'_, Message> = if m.can_seek && !m.track_id.is_empty() {
                        slider(0.0..=1.0, pos, |p| Message::Live(Action::Seek(p)))
                            .step(0.001)
                            .height(18)
                            .on_release(Message::Live(Action::SeekEnd))
                            .class(cosmic::theme::style::iced::Slider::Custom {
                                active: Rc::new(rail),
                                hovered: Rc::new(rail),
                                dragging: Rc::new(rail),
                            })
                            .into()
                    } else {
                        determinate_linear(pos).width(Length::Fill).girth(4.).into()
                    };
                    card = card.push(
                        row![
                            label(
                                stamp((pos as f64 * m.length_us as f64) as u64 / 1_000_000),
                                12.,
                                alpha(on, 0.72)
                            ),
                            bar,
                            label(
                                stamp(m.length_us as u64 / 1_000_000),
                                12.,
                                alpha(on, 0.72)
                            )
                        ]
                        .spacing(8)
                        .align_y(Alignment::Center),
                    );
                }
                card = card.push(space::vertical().height(9));
                let buttons = row![
                    circle_button(
                        "media-skip-backward-symbolic",
                        "Previous",
                        m.can_previous
                            .then(|| run(Command::MediaPrevious { player: player() })),
                        42.,
                        false,
                        true,
                        palette
                    ),
                    circle_button(
                        if m.is_playing() {
                            "media-playback-pause-symbolic"
                        } else {
                            "media-playback-start-symbolic"
                        },
                        if m.is_playing() { "Pause" } else { "Play" },
                        m.can_toggle
                            .then(|| run(Command::MediaPlayPause { player: player() })),
                        44.,
                        true,
                        false,
                        palette
                    ),
                    circle_button(
                        "media-skip-forward-symbolic",
                        "Next",
                        m.can_next.then(|| run(Command::MediaNext { player: player() })),
                        42.,
                        false,
                        true,
                        palette
                    )
                ]
                .spacing(19)
                .align_y(Alignment::Center);
                card = card.push(iced_container(buttons).center_x(Length::Fill));
                card.into()
            }
            LiveKind::Transfer => {
                let t = a.transfer.as_ref().unwrap();
                let mut controls = Vec::new();
                if let Some(pager) = self.pager(kind, palette) {
                    controls.push(pager);
                }
                controls.push(circle_button(
                    "pan-up-symbolic",
                    "Collapse",
                    self.collapse_action(),
                    30.,
                    false,
                    false,
                    palette,
                ));
                let status = match t.state {
                    TransferState::Active => {
                        if t.outgoing {
                            format!("Sending · {}% · {}", t.percent, t.device_name)
                        } else {
                            format!("{}% · {}", t.percent, t.device_name)
                        }
                    }
                    TransferState::Done => {
                        let verb = if t.outgoing { "Sent" } else { "Complete" };
                        format!("{verb} · {}", t.device_name)
                    }
                    TransferState::Failed => {
                        t.error.clone().unwrap_or_else(|| "Transfer failed".into())
                    }
                };
                let icon_name = if t.outgoing {
                    "document-send-symbolic"
                } else {
                    "folder-download-symbolic"
                };
                let header = card_header(
                    glyph_tile(icon_name, kind, 36., palette),
                    short(
                        if t.file_name.is_empty() {
                            if t.outgoing { "File" } else { kind.label() }
                        } else {
                            &t.file_name
                        },
                        27,
                    ),
                    short(&status, 40),
                    controls,
                    palette,
                );
                let mut card = column![header]
                    .spacing(0)
                    .width(Length::Fill)
                    .padding([20, 20, 20, 20]);
                card = card.push(space::vertical().height(12));
                card = card.push(
                    determinate_linear(t.percent as f32 / 100.)
                        .width(Length::Fill)
                        .girth(4.),
                );
                card = card.push(space::vertical().height(8));
                let details = if t.total > 0 {
                    format!("{} of {}", file_size(t.transferred), file_size(t.total))
                } else if t.outgoing {
                    "Sending file…".into()
                } else {
                    "Receiving file…".into()
                };
                card = card.push(
                    row![
                        label(details, 12., gray),
                        space::horizontal(),
                        label(format!("{}%", t.percent), 12., gray),
                    ]
                    .align_y(Alignment::Center),
                );
                card.into()
            }
            LiveKind::Pairing => {
                let request = a.pairing.as_ref().unwrap();
                let mut controls = Vec::new();
                if let Some(pager) = self.pager(kind, palette) {
                    controls.push(pager);
                }
                controls.push(circle_button(
                    "pan-up-symbolic",
                    "Collapse",
                    self.collapse_action(),
                    30.,
                    false,
                    false,
                    palette,
                ));
                let decide = |accept| {
                    run(Command::Pair {
                        request: request.clone(),
                        accept,
                    })
                };
                let header = card_header(
                    glyph_tile(kind.icon(), kind, 36., palette),
                    format!("Pair with {}?", short(&request.name, 22)),
                    "KDE Connect".into(),
                    controls,
                    palette,
                );
                let mut card = column![header]
                    .spacing(0)
                    .width(Length::Fill)
                    .padding([20, 20, 20, 20]);
                card = card.push(space::vertical().height(17));
                card = card.push(
                    row![
                        action_button("Accept", true, None, Some(decide(true)), palette),
                        action_button("Decline", false, None, Some(decide(false)), palette),
                    ]
                    .spacing(7),
                );
                card.into()
            }
        }
    }
}
