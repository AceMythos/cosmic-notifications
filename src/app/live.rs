use super::*;
use crate::live_alerts::{Command, Event, LiveAlerts, LiveKind, MediaAlert, TransferState};
use iced::platform_specific::shell::wayland::commands::layer_surface::{
    set_keyboard_interactivity, set_size,
};
use iced::widget::column;
use iced::widget::slider;
use std::rc::Rc;

const IDLE: Duration = Duration::from_secs(2);
const OPEN: Duration = Duration::from_millis(320);
const CLOSE: Duration = Duration::from_millis(280);

#[derive(Default)]
pub(super) struct State {
    pub(super) id: Option<SurfaceId>,
    size: (u32, u32),
    expanded: bool,
    left_at: Option<Instant>,
    opening: Option<Instant>,
    closing: Option<Instant>,
    seek: Option<f32>,
    wave: u8,
    selected: Option<LiveKind>,
    alerts: LiveAlerts,
    sender: Option<mpsc::Sender<Command>>,
    draft: String,
    sending: bool,
}

#[derive(Debug, Clone)]
pub(super) enum Action {
    Event(Event),
    Expand,
    Frame,
    Hover(SurfaceId, bool),
    Select(LiveKind),
    Seek(f32),
    SeekEnd,
    Collapse(SurfaceId),
    Cycle(bool),
    Run(Command),
    Draft(String),
    Send(String, String),
}

fn height(kind: LiveKind, alerts: &LiveAlerts) -> u32 {
    match kind {
        LiveKind::Media => 182,
        LiveKind::Message => alerts.message.as_ref().map_or(0, |m| {
            128 + 46 * u32::from(!m.reply_id.is_empty()) + 38 * m.actions.len().min(3) as u32
        }),
        LiveKind::Pairing => 138,
        LiveKind::Transfer => 112,
        _ => 102,
    }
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
    fn hover_holds_open_and_each_exit_gets_two_seconds() {
        let start = Instant::now();
        let mut state = State {
            expanded: true,
            ..State::default()
        };
        state.tick(start + Duration::from_secs(10));
        assert!(state.closing.is_none());
        state.hover(false, start + Duration::from_secs(11));
        state.hover(true, start + Duration::from_secs(12));
        state.tick(start + Duration::from_secs(16));
        assert!(state.closing.is_none());
        let start = start + Duration::from_secs(17);
        state.hover(false, start);
        state.tick(start + Duration::from_millis(1999));
        assert!(state.closing.is_none());
        state.tick(start + Duration::from_secs(2));
        assert!(state.closing.is_some());
        state.tick(start + IDLE + CLOSE);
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
        state.tick(start + IDLE);
        assert!(state.closing.is_none());
        state.draft.clear();
        state.seek = Some(0.5);
        state.tick(start + IDLE);
        assert!(state.closing.is_none());
    }
}

impl CosmicNotifications {
    pub(super) fn live_offset(&self) -> i32 {
        self.live.id.map_or(0, |_| self.live.size.1 as i32 + 5)
    }

    pub(super) fn update_live(&mut self, action: Action) -> Task<Message> {
        let old_offset = self.live_offset();
        let live = &mut self.live;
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
            Action::Frame => live.tick(Instant::now()),
            Action::Hover(id, inside) if live.id == Some(id) && live.expanded => {
                live.hover(inside, Instant::now());
            }
            Action::Hover(..) => return Task::none(),
            Action::Expand => {
                let now = Instant::now();
                live.left_at = None;
                live.opening = Some(now);
                live.expanded = true;
            }
            Action::Select(kind) => {
                live.selected = Some(kind);
                live.collapse(Instant::now());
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
            Action::Collapse(id) if Some(id) == live.id => live.collapse(Instant::now()),
            Action::Collapse(_) => return Task::none(),
            Action::Cycle(forward) => {
                let kinds = live.alerts.kinds();
                if let Some(i) = kinds.iter().position(|k| Some(*k) == live.selected) {
                    let step = if forward { 1 } else { kinds.len() - 1 };
                    live.selected = Some(kinds[(i + step) % kinds.len()]);
                }
            }
            Action::Draft(value) => {
                if !live.sending {
                    live.draft = value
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
        }
        let surface = self.sync_live();
        if old_offset != self.live_offset() {
            Task::batch([surface, self.sync_popup_margins()])
        } else {
            surface
        }
    }

    pub(super) fn sync_live(&mut self) -> Task<Message> {
        let allowed = self.popup_allowed();
        let live = &mut self.live;
        if !allowed || live.alerts.is_empty() {
            live.expanded = false;
            live.closing = None;
            live.opening = None;
            live.seek = None;
            return live
                .id
                .take()
                .map(destroy_layer_surface)
                .unwrap_or_else(Task::none);
        }
        let (width, height) = if live.expanded {
            (
                392,
                (36 + live
                    .alerts
                    .kinds()
                    .into_iter()
                    .map(|k| height(k, &live.alerts) + 10)
                    .sum::<u32>())
                .min(640),
            )
        } else {
            (
                match live.selected {
                    Some(LiveKind::Timer) => 132,
                    Some(LiveKind::Media) => 120,
                    _ => 164,
                },
                34,
            )
        };
        let keyboard = if live.expanded {
            KeyboardInteractivity::OnDemand
        } else {
            KeyboardInteractivity::None
        };
        if let Some(id) = live.id {
            if live.size == (width, height) {
                return Task::none();
            }
            live.size = (width, height);
            return Task::batch([
                set_size(id, Some(width), Some(height)),
                set_keyboard_interactivity(id, keyboard),
            ]);
        }
        let id = SurfaceId::unique();
        live.size = (width, height);
        live.id = Some(id);
        live.opening = Some(Instant::now());
        get_layer_surface(SctkLayerSurfaceSettings {
            id,
            layer: Layer::Top,
            anchor: Anchor::TOP,
            exclusive_zone: 0,
            keyboard_interactivity: keyboard,
            namespace: "cosmic-live-alerts".into(),
            margin: IcedMargin {
                top: 5,
                left: 0,
                right: 0,
                bottom: 0,
            },
            size: Some((Some(width), Some(height))),
            output: IcedOutput::Active,
            size_limits: Limits::NONE.max_width(392.).max_height(640.),
            ..Default::default()
        })
    }
}

fn glass(mini: bool) -> cosmic::theme::Container<'static> {
    cosmic::theme::Container::custom(move |_| iced_container::Style {
        background: Some(if mini {
            Background::Color(Color::BLACK)
        } else {
            Background::Gradient(Gradient::Linear(
                Linear::new(Radians(std::f32::consts::PI))
                    .add_stop(0., Color::from_rgb8(3, 3, 5))
                    .add_stop(0.8, Color::from_rgb8(25, 25, 27))
                    .add_stop(1., Color::from_rgb8(37, 37, 40)),
            ))
        }),
        border: Border {
            width: 1.,
            color: alpha(Color::WHITE, 0.16),
            radius: if mini { 17. } else { 32. }.into(),
        },
        icon_color: Some(Color::WHITE),
        ..Default::default()
    })
}

fn glyph(kind: LiveKind, size: u16) -> Element<'static, Message> {
    let tint = match kind {
        LiveKind::Timer | LiveKind::Transfer => Color::from_rgb8(105, 170, 255),
        LiveKind::Message => Color::from_rgb8(145, 229, 178),
        LiveKind::Pairing => Color::from_rgb8(255, 194, 100),
        LiveKind::Media => Color::from_rgb8(239, 169, 214),
    };
    iced_container(icon::from_name(kind.icon()).size(size).symbolic(true))
        .class(cosmic::theme::Container::custom(move |_| {
            iced_container::Style {
                icon_color: Some(tint),
                ..Default::default()
            }
        }))
        .into()
}

fn run(cmd: Command) -> Message {
    Message::Live(Action::Run(cmd))
}

fn round(
    name: &'static str,
    title: &'static str,
    action: Option<Message>,
    primary: bool,
) -> Element<'static, Message> {
    let size = if primary { 46. } else { 36. };
    let style = move |a| button::Style {
        background: Some(Background::Color(if title == "Collapse" {
            Color::from_rgb8(20, 20, 22)
        } else {
            alpha(Color::WHITE, a)
        })),
        icon_color: Some(if primary { Color::BLACK } else { Color::WHITE }),
        border_radius: (size / 2.).into(),
        ..button::Style::new()
    };
    button::custom(
        iced_container(
            icon::from_name(name)
                .size(if primary { 24 } else { 20 })
                .symbolic(true),
        )
        .center(size),
    )
    .name(title)
    .padding(0)
    .on_press_maybe(action)
    .class(cosmic::theme::Button::Custom {
        active: Box::new(move |_, _| style(if primary { 1. } else { 0. })),
        hovered: Box::new(move |_, _| style(if primary { 0.9 } else { 0.15 })),
        pressed: Box::new(move |_, _| style(if primary { 0.8 } else { 0.24 })),
        disabled: Box::new(move |_| button::Style {
            icon_color: Some(alpha(Color::WHITE, 0.32)),
            ..style(0.)
        }),
    })
    .into()
}

fn cover(m: &MediaAlert, size: f32) -> Element<'static, Message> {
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
        Color::WHITE,
        cosmic::font::semibold(),
    ))
    .center(size)
    .class(cosmic::theme::Container::custom(move |_| {
        iced_container::Style {
            background: Some(Background::Gradient(Gradient::Linear(
                Linear::new(Radians(2.3))
                    .add_stop(0., Color::from_rgb8(202, 98, 130))
                    .add_stop(1., Color::from_rgb8(80, 45, 91)),
            ))),
            border: Border {
                radius: (size * 0.24).into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }))
    .into()
}

fn rail(_: &cosmic::Theme) -> slider::Style {
    slider::Style {
        rail: slider::Rail {
            backgrounds: (
                Color::from_rgb8(248, 186, 196).into(),
                Color::from_rgb8(69, 69, 72).into(),
            ),
            width: 5.,
            border: Border {
                radius: 3.0.into(),
                ..Default::default()
            },
        },
        handle: slider::Handle {
            shape: slider::HandleShape::Circle { radius: 4. },
            background: Color::WHITE.into(),
            border_width: 0.,
            border_color: Color::TRANSPARENT,
        },
        breakpoint: slider::Breakpoint {
            color: Color::TRANSPARENT,
        },
    }
}

impl State {
    pub(super) fn frames(&self) -> Subscription<Message> {
        let ms = if self.id.is_none() {
            return Subscription::none();
        } else if self.opening.is_some() || self.closing.is_some() {
            16
        } else if self.expanded && self.left_at.is_some() {
            100
        } else if !self.expanded
            && self.selected == Some(LiveKind::Media)
            && self
                .alerts
                .media
                .as_ref()
                .is_some_and(MediaAlert::is_playing)
        {
            80
        } else {
            return Subscription::none();
        };
        iced::time::every(Duration::from_millis(ms)).map(|_| Message::Live(Action::Frame))
    }

    fn hover(&mut self, inside: bool, now: Instant) {
        self.left_at = if inside { None } else { Some(now) };
    }

    fn collapse(&mut self, now: Instant) {
        if self.expanded && self.closing.is_none() {
            self.opening = None;
            self.closing = Some(now);
        }
    }

    fn tick(&mut self, now: Instant) {
        self.wave = self.wave.wrapping_add(1);
        if self.opening.is_some_and(|t| now.duration_since(t) >= OPEN) {
            self.opening = None;
        }
        if let Some(t) = self.closing {
            if now.duration_since(t) >= CLOSE {
                self.expanded = false;
                self.closing = None;
                self.seek = None;
                self.opening = Some(now);
            }
        } else if self.expanded
            && self.seek.is_none()
            && self.draft.is_empty()
            && !self.sending
            && self.left_at.is_some_and(|t| now.duration_since(t) >= IDLE)
        {
            self.collapse(now);
        }
    }

    fn animate<'a>(&self, content: Element<'a, Message>) -> Element<'a, Message> {
        let (scale, shift) = if let Some(start) = self.closing {
            let p = (start.elapsed().as_secs_f32() / CLOSE.as_secs_f32()).min(1.);
            (1. - 0.68 * p * p, -12. * p)
        } else if let Some(start) = self.opening {
            let p = (1. - start.elapsed().as_secs_f32() / OPEN.as_secs_f32())
                .max(0.)
                .powi(3);
            if self.expanded {
                (1. - 0.16 * p, -12. * p)
            } else {
                (1. - 0.2 * p, 12. * p)
            }
        } else {
            return content;
        };
        // The pinned Float widget uses iced's own theme. Keep COSMIC styling on its child.
        let inner = iced::widget::themer(Some(cosmic::theme::active()), content);
        let float = iced::widget::float::<Message, iced::Theme, cosmic::Renderer>(inner)
            .scale(scale)
            .translate(move |bounds, _| Vector::new(0., shift - (1. - scale) * bounds.height / 2.));
        iced::widget::themer(Some(iced::Theme::Dark), float).into()
    }

    fn run(&self, cmd: Command) -> bool {
        let Some(tx) = &self.sender else { return false };
        tx.try_send(cmd)
            .map_err(|err| tracing::warn!("Live alert command unavailable: {err}"))
            .is_ok()
    }

    pub(super) fn view(&self) -> Element<'_, Message> {
        let (Some(id), Some(kind)) = (self.id, self.selected) else {
            return space::horizontal().into();
        };
        let a = &self.alerts;
        if !self.expanded {
            let value = match kind {
                LiveKind::Timer => a
                    .timer
                    .as_ref()
                    .map(|t| stamp(t.remaining().as_secs_f64().ceil() as u64)),
                LiveKind::Media => a
                    .media
                    .as_ref()
                    .map(|m| if m.is_playing() { "Playing" } else { "Paused" }.into()),
                LiveKind::Transfer => a.transfer.as_ref().map(|t| format!("{}%", t.percent)),
                LiveKind::Message => a.message.as_ref().map(|m| short(&m.app_name, 11)),
                LiveKind::Pairing => Some("Pair device?".into()),
            }
            .unwrap_or_default();
            let mut content = if let Some(m) = &a.media
                && kind == LiveKind::Media
            {
                let mut wave = row![].align_y(Alignment::Center).spacing(2);
                for n in 0..8 {
                    let h = if m.is_playing() {
                        5. + 12. * (self.wave as f32 * 0.42 + n as f32 * 1.7).sin().abs()
                    } else {
                        4.
                    };
                    wave = wave.push(
                        iced_container(space::horizontal())
                            .width(2)
                            .height(h)
                            .class(cosmic::theme::Container::custom(|_| {
                                iced_container::Style {
                                    background: Some(Color::WHITE.into()),
                                    border: Border {
                                        radius: 1.0.into(),
                                        ..Default::default()
                                    },
                                    ..Default::default()
                                }
                            })),
                    );
                }
                row![cover(m, 24.), space::horizontal(), wave]
            } else {
                row![
                    glyph(kind, 20),
                    space::horizontal(),
                    label_font(value, 14., Color::WHITE, cosmic::font::semibold())
                ]
            }
            .align_y(Alignment::Center);
            if a.kinds().len() > 1 {
                content = content.push(label("  •", 13., Color::WHITE));
            }
            return self.animate(
                mouse_area(
                    iced_container(content)
                        .padding([0, 12])
                        .center_y(34)
                        .width(Length::Fill)
                        .class(glass(true)),
                )
                .on_press(Message::Live(Action::Expand))
                .interaction(iced::mouse::Interaction::Pointer)
                .on_scroll(|delta| {
                    let y = match delta {
                        iced::mouse::ScrollDelta::Lines { y, .. }
                        | iced::mouse::ScrollDelta::Pixels { y, .. } => y,
                    };
                    Message::Live(Action::Cycle(y < 0.))
                })
                .into(),
            );
        }
        let mut kinds = a.kinds();
        kinds.sort_by_key(|k| *k != kind);
        let mut stack = column![].spacing(10).width(Length::Fill);
        for k in kinds {
            stack = stack.push(
                mouse_area(
                    iced_container(self.card(k))
                        .padding([16, 18])
                        .width(Length::Fill)
                        .center_y(height(k, a) as f32)
                        .class(glass(false)),
                )
                .on_press(Message::Live(Action::Select(k))),
            );
        }
        let stack = column![
            iced::widget::scrollable(stack).height(Length::Fill),
            iced_container(round(
                "pan-up-symbolic",
                "Collapse",
                Some(Message::Live(Action::Collapse(id))),
                false
            ))
            .center_x(Length::Fill)
            .height(36)
        ]
        .spacing(10);
        self.animate(stack.into())
    }

    fn card(&self, kind: LiveKind) -> Element<'_, Message> {
        let a = &self.alerts;
        let white = Color::WHITE;
        let gray = alpha(white, 0.72);
        let title = |s: String| label_font(s, 18., white, cosmic::font::semibold());
        let mut header = row![glyph(kind, 32)].spacing(14).align_y(Alignment::Center);
        match kind {
            LiveKind::Timer => {
                let t = a.timer.as_ref().unwrap();
                header = header.push(
                    column![
                        label(short(&t.description, 23), 13., gray),
                        label_font(
                            stamp(t.remaining().as_secs_f64().ceil() as u64),
                            31.,
                            white,
                            cosmic::font::semibold()
                        )
                    ]
                    .width(Length::Fill),
                );
                if let Some(unit_name) = &t.unit_name {
                    header = header.push(pill(
                        "Stop",
                        false,
                        run(Command::StopTimer {
                            unit_name: unit_name.clone(),
                        }),
                    ));
                }
                header.into()
            }
            LiveKind::Transfer => {
                let t = a.transfer.as_ref().unwrap();
                let status = match t.state {
                    TransferState::Active => format!("{}% · {}", t.percent, t.device_name),
                    TransferState::Done => format!("Complete · {}", t.device_name),
                    TransferState::Failed => {
                        t.error.clone().unwrap_or_else(|| "Transfer failed".into())
                    }
                };
                header = header.push(column![
                    title(short(
                        if t.file_name.is_empty() {
                            kind.label()
                        } else {
                            &t.file_name
                        },
                        27
                    )),
                    label(short(&status, 36), 14., gray)
                ]);
                column![
                    header,
                    determinate_linear(t.percent as f32 / 100.)
                        .width(Length::Fill)
                        .girth(5.)
                ]
                .spacing(12)
                .into()
            }
            LiveKind::Media => {
                let m = a.media.as_ref().unwrap();
                let player = || m.player.clone();
                let source = m.identity.split(" - ").next().unwrap_or(&m.identity);
                header = row![
                    cover(m, 52.),
                    column![
                        label(short(source, 28), 11.5, Color::from_rgb8(246, 180, 192)),
                        title(short(
                            if m.title.is_empty() {
                                &m.identity
                            } else {
                                &m.title
                            },
                            23
                        )),
                        label(short(&m.artist, 29), 13., gray)
                    ]
                    .width(Length::Fill),
                    glyph(kind, 22)
                ]
                .align_y(Alignment::Center)
                .spacing(12);
                let mut card = column![header].spacing(9);
                if m.length_us > 0 {
                    let pos =
                        self.seek.unwrap_or(
                            (m.position_us as f64 / m.length_us as f64).clamp(0., 1.) as f32,
                        );
                    let bar: Element<'_, Message> = if m.can_seek && !m.track_id.is_empty() {
                        iced::widget::slider(0.0..=1.0, pos, |p| Message::Live(Action::Seek(p)))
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
                        determinate_linear(pos).width(Length::Fill).girth(5.).into()
                    };
                    card = card.push(
                        row![
                            label(
                                stamp((pos as f64 * m.length_us as f64) as u64 / 1_000_000),
                                12.,
                                gray
                            ),
                            bar,
                            label(stamp(m.length_us as u64 / 1_000_000), 12., gray)
                        ]
                        .spacing(8)
                        .align_y(Alignment::Center),
                    );
                }
                let buttons = row![
                    round(
                        "media-skip-backward-symbolic",
                        "Previous",
                        m.can_previous
                            .then(|| run(Command::MediaPrevious { player: player() })),
                        false
                    ),
                    round(
                        if m.is_playing() {
                            "media-playback-pause-symbolic"
                        } else {
                            "media-playback-start-symbolic"
                        },
                        if m.is_playing() { "Pause" } else { "Play" },
                        m.can_toggle
                            .then(|| run(Command::MediaPlayPause { player: player() })),
                        true
                    ),
                    round(
                        "media-skip-forward-symbolic",
                        "Next",
                        m.can_next
                            .then(|| run(Command::MediaNext { player: player() })),
                        false
                    )
                ]
                .spacing(24)
                .align_y(Alignment::Center);
                card.push(iced_container(buttons).center_x(Length::Fill))
                    .into()
            }
            LiveKind::Pairing => {
                let request = a.pairing.as_ref().unwrap();
                let decide = |accept| {
                    run(Command::Pair {
                        request: request.clone(),
                        accept,
                    })
                };
                column![
                    header.push(column![
                        label("Pairing request", 13., gray),
                        title(short(&request.name, 24)),
                        label(short(&request.device_id, 36), 12., gray)
                    ]),
                    row![
                        space::horizontal(),
                        pill("Decline", false, decide(false)),
                        pill("Accept", true, decide(true))
                    ]
                    .spacing(10)
                ]
                .spacing(12)
                .into()
            }
            LiveKind::Message => {
                let m = a.message.as_ref().unwrap();
                let act = |action| {
                    run(Command::PhoneAction {
                        device_id: m.device_id.clone(),
                        notif_id: m.notif_id.clone(),
                        internal_id: m.internal_id.clone(),
                        action,
                    })
                };
                header = header.push(
                    column![
                        label(short(&m.device_name, 18), 13., gray),
                        title(short(&m.app_name, 16))
                    ]
                    .width(Length::Fill),
                );
                if a.message_count > 1 && self.draft.is_empty() && !self.sending {
                    header = header.push(pill("Next", false, run(Command::NextMessage)));
                }
                if m.dismissable {
                    header = header.push(round(
                        "window-close-symbolic",
                        "Dismiss",
                        Some(act(None)),
                        false,
                    ));
                }
                let body = [m.title.as_str(), m.text.as_str()]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(": ");
                let mut card = column![header, label(short(&body, 70), 14., white)].spacing(9);
                for action in m.actions.iter().take(3) {
                    card = card.push(pill(short(action, 36), false, act(Some(action.clone()))));
                }
                if !m.reply_id.is_empty() {
                    let send = Message::Live(Action::Send(m.device_id.clone(), m.notif_id.clone()));
                    let submit = send.clone();
                    let input = text_input("Reply…", &self.draft)
                        .on_input(|s| Message::Live(Action::Draft(s)))
                        .on_submit(move |_| submit.clone())
                        .width(Length::Fill);
                    card = card.push(
                        row![input, pill("Send", true, send)]
                            .spacing(8)
                            .align_y(Alignment::Center),
                    );
                }
                card.into()
            }
        }
    }
}
