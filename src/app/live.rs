use super::*;
use crate::live_alerts::{Command, Event, LiveAlerts, LiveKind, TransferState};
use iced::platform_specific::shell::wayland::commands::layer_surface::{
    set_keyboard_interactivity, set_size,
};
use iced::widget::column;

#[derive(Default)]
pub(super) struct State {
    pub(super) id: Option<SurfaceId>,
    size: (u32, u32),
    expanded: bool,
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
    Collapse(SurfaceId),
    Cycle(bool),
    Run(Command),
    Draft(String),
    Send(String, String),
}

fn height(kind: LiveKind) -> u32 {
    match kind {
        LiveKind::Media => 164,
        LiveKind::Message => 170,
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
            Action::Expand => live.expanded = true,
            Action::Collapse(id) if Some(id) == live.id => live.expanded = false,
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
                    .map(|k| height(k) + 10)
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
                    .add_stop(0., Color::from_rgba8(1, 1, 2, 0.97))
                    .add_stop(0.8, Color::from_rgba8(25, 25, 27, 0.94))
                    .add_stop(1., Color::from_rgba8(41, 41, 42, 0.89)),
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
        LiveKind::Hotspot | LiveKind::Message => Color::from_rgb8(145, 229, 178),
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

impl State {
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
                LiveKind::Hotspot => a.hotspot.as_ref().map(|h| short(&h.ssid, 11)),
                LiveKind::Transfer => a.transfer.as_ref().map(|t| format!("{}%", t.percent)),
                LiveKind::Message => a.message.as_ref().map(|m| short(&m.title, 11)),
            }
            .unwrap_or_default();
            let mut content = row![
                glyph(kind, 20),
                space::horizontal(),
                label_font(value, 14., Color::WHITE, cosmic::font::semibold())
            ]
            .align_y(Alignment::Center);
            if a.kinds().len() > 1 {
                content = content.push(label("  •", 13., Color::WHITE));
            }
            return mouse_area(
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
            .into();
        }
        let mut kinds = a.kinds();
        kinds.sort_by_key(|k| *k != kind);
        let mut stack = column![].spacing(10).width(Length::Fill);
        for k in kinds {
            stack = stack.push(
                iced_container(self.card(k))
                    .padding([16, 18])
                    .width(Length::Fill)
                    .center_y(height(k) as f32)
                    .class(glass(false)),
            );
        }
        column![
            iced::widget::scrollable(stack).height(Length::Fill),
            iced_container(pill("Collapse", false, Message::Live(Action::Collapse(id))))
                .center_x(Length::Fill)
                .height(36)
        ]
        .spacing(10)
        .into()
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
            LiveKind::Hotspot => {
                let h = a.hotspot.as_ref().unwrap();
                header
                    .push(
                        column![label(kind.label(), 13., gray), title(short(&h.ssid, 19))]
                            .width(Length::Fill),
                    )
                    .push(pill(
                        "Turn off",
                        false,
                        run(Command::HotspotDeactivate {
                            connection_path: h.connection_path.clone(),
                        }),
                    ))
                    .into()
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
                header = header.push(column![
                    title(short(
                        if m.title.is_empty() {
                            &m.player
                        } else {
                            &m.title
                        },
                        27
                    )),
                    label(short(&m.artist, 34), 13., gray)
                ]);
                let mut card = column![header].spacing(10);
                if m.length_us > 0 {
                    let pos = (m.position_us as f64 / m.length_us as f64).clamp(0., 1.) as f32;
                    let bar: Element<'_, Message> = if m.can_seek && !m.track_id.is_empty() {
                        iced::widget::slider(0.0..=1.0, pos, move |p| {
                            run(Command::MediaSeek {
                                player: m.player.clone(),
                                track_id: m.track_id.clone(),
                                position_us: (p as f64 * m.length_us as f64) as i64,
                            })
                        })
                        .step(0.001)
                        .into()
                    } else {
                        determinate_linear(pos).width(Length::Fill).girth(5.).into()
                    };
                    card = card.push(
                        row![
                            label(stamp(m.position_us as u64 / 1_000_000), 12., gray),
                            bar,
                            label(stamp(m.length_us as u64 / 1_000_000), 12., gray)
                        ]
                        .spacing(8)
                        .align_y(Alignment::Center),
                    );
                }
                let mut buttons = row![space::horizontal()].spacing(10);
                if m.can_previous {
                    buttons = buttons.push(pill(
                        "Previous",
                        false,
                        run(Command::MediaPrevious { player: player() }),
                    ))
                }
                if m.can_toggle {
                    buttons = buttons.push(pill(
                        if m.is_playing() { "Pause" } else { "Play" },
                        true,
                        run(Command::MediaPlayPause { player: player() }),
                    ))
                }
                if m.can_next {
                    buttons = buttons.push(pill(
                        "Next",
                        false,
                        run(Command::MediaNext { player: player() }),
                    ))
                }
                card.push(buttons.push(space::horizontal())).into()
            }
            LiveKind::Message => {
                let m = a.message.as_ref().unwrap();
                let send = Message::Live(Action::Send(m.device_id.clone(), m.notif_id.clone()));
                let submit = send.clone();
                header = header
                    .push(
                        column![
                            label(short(&m.app_name, 23), 13., gray),
                            title(short(&m.title, 20))
                        ]
                        .width(Length::Fill),
                    )
                    .push(pill(
                        "Dismiss",
                        false,
                        run(Command::MessageDismiss {
                            device_id: m.device_id.clone(),
                            notif_id: m.notif_id.clone(),
                        }),
                    ));
                let input = text_input("Reply…", &self.draft)
                    .on_input(|s| Message::Live(Action::Draft(s)))
                    .on_submit(move |_| submit.clone())
                    .width(Length::Fill);
                column![
                    header,
                    label(short(&m.text, 70), 14., white),
                    row![input, pill("Send", true, send)]
                        .spacing(8)
                        .align_y(Alignment::Center)
                ]
                .spacing(9)
                .into()
            }
        }
    }
}
