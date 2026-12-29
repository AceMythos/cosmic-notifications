//! Live Alerts backed by D-Bus and read-only phone timer data.
//!
//! Sources:
//! - OnePlus Clock on an authorized USB device and named systemd countdowns
//! - MPRIS players (`org.mpris.MediaPlayer2.*`)
//! - NetworkManager hotspot connections (`org.freedesktop.NetworkManager`)
//! - KDE Connect share transfer signals (`org.kde.kdeconnect.device.share`)
//! - KDE Connect notifications with a reply ID

use cosmic::iced::{
    Subscription,
    futures::{SinkExt, StreamExt},
    stream,
};
use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc::{self, Sender};
use tracing::{debug, warn};
use zbus::{Connection, MatchRule, MessageStream};
use zbus::{ObjectPath, OwnedObjectPath, OwnedVariant as OwnedValue};

const KDE_SERVICE: &str = "org.kde.kdeconnect";
const KDE_DAEMON_PATH: &str = "/modules/kdeconnect";
const NM_SERVICE: &str = "org.freedesktop.NetworkManager";
const NM_PATH: &str = "/org/freedesktop/NetworkManager";
const SYSTEMD_SERVICE: &str = "org.freedesktop.systemd1";
const SYSTEMD_PATH: &str = "/org/freedesktop/systemd1";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// Keep finished/failed transfer cards visible briefly so the result is readable.
const TRANSFER_DONE_HOLD: Duration = Duration::from_secs(4);
const TRANSFER_FAIL_HOLD: Duration = Duration::from_secs(6);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveKind {
    Timer,
    Media,
    Hotspot,
    Transfer,
    Message,
}

impl LiveKind {
    pub const ALL: [LiveKind; 5] = [
        LiveKind::Timer,
        LiveKind::Media,
        LiveKind::Hotspot,
        LiveKind::Transfer,
        LiveKind::Message,
    ];

    pub fn label(self) -> &'static str {
        match self {
            LiveKind::Timer => "Timer",
            LiveKind::Media => "Music",
            LiveKind::Hotspot => "Hotspot",
            LiveKind::Transfer => "Transfer",
            LiveKind::Message => "Message",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            LiveKind::Timer => "alarm-symbolic",
            LiveKind::Media => "audio-x-generic-symbolic",
            LiveKind::Hotspot => "network-wireless-hotspot-symbolic",
            LiveKind::Transfer => "folder-download-symbolic",
            LiveKind::Message => "mail-unread-symbolic",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TimerAlert {
    pub unit_name: Option<String>,
    pub description: String,
    pub next_elapse_unix_us: u64,
}

impl TimerAlert {
    pub fn remaining(&self) -> Duration {
        let now_us = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_micros().min(u128::from(u64::MAX)) as u64)
            .unwrap_or(0);
        Duration::from_micros(self.next_elapse_unix_us.saturating_sub(now_us))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct MediaAlert {
    pub player: String,
    pub title: String,
    pub artist: String,
    pub playback_status: String,
    pub position_us: i64,
    pub length_us: i64,
    pub track_id: String,
    pub can_seek: bool,
    pub can_toggle: bool,
    pub can_next: bool,
    pub can_previous: bool,
}

impl MediaAlert {
    pub fn is_playing(&self) -> bool {
        self.playback_status.eq_ignore_ascii_case("Playing")
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct HotspotAlert {
    pub connection_path: String,
    pub id: String,
    pub ssid: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferState {
    Active,
    Done,
    Failed,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TransferAlert {
    pub transfer_id: String,
    pub device_id: String,
    pub device_name: String,
    pub file_name: String,
    pub transferred: u64,
    pub total: u64,
    pub percent: i32,
    pub state: TransferState,
    pub destination: Option<String>,
    pub error: Option<String>,
    pub started_at: Instant,
    pub finished_at: Option<Instant>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MessageAlert {
    pub device_id: String,
    pub device_name: String,
    pub notif_id: String,
    pub app_name: String,
    pub title: String,
    pub text: String,
    pub reply_id: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LiveAlerts {
    pub timer: Option<TimerAlert>,
    pub media: Option<MediaAlert>,
    pub hotspot: Option<HotspotAlert>,
    pub transfer: Option<TransferAlert>,
    pub message: Option<MessageAlert>,
}

impl LiveAlerts {
    pub fn has(&self, kind: LiveKind) -> bool {
        match kind {
            LiveKind::Timer => self.timer.is_some(),
            LiveKind::Media => self.media.is_some(),
            LiveKind::Hotspot => self.hotspot.is_some(),
            LiveKind::Transfer => self.transfer.is_some(),
            LiveKind::Message => self.message.is_some(),
        }
    }

    pub fn kinds(&self) -> Vec<LiveKind> {
        LiveKind::ALL
            .into_iter()
            .filter(|kind| self.has(*kind))
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.kinds().is_empty()
    }
}

#[derive(Clone, Debug)]
pub enum Command {
    StopTimer {
        unit_name: String,
    },
    MediaPlayPause {
        player: String,
    },
    MediaNext {
        player: String,
    },
    MediaPrevious {
        player: String,
    },
    MediaSeek {
        player: String,
        track_id: String,
        position_us: i64,
    },
    HotspotDeactivate {
        connection_path: String,
    },
    MessageReply {
        device_id: String,
        notif_id: String,
        reply_id: String,
        text: String,
    },
    MessageDismiss {
        device_id: String,
        notif_id: String,
    },
}

#[derive(Clone, Debug)]
pub enum Event {
    Ready(Sender<Command>),
    Snapshot(LiveAlerts),
    ReplyResult(String, bool),
}

enum Internal {
    TransferStarted {
        device_id: String,
        transfer_id: String,
        file_name: String,
        total: u64,
    },
    TransferProgress {
        device_id: String,
        transfer_id: String,
        transferred: u64,
        total: u64,
        percent: i32,
    },
    TransferFinished {
        device_id: String,
        transfer_id: String,
        url: String,
    },
    TransferFailed {
        device_id: String,
        transfer_id: String,
        error: String,
    },
}

pub fn live_alerts() -> Subscription<Event> {
    struct LiveAlertsWorker;

    Subscription::run_with(std::any::TypeId::of::<LiveAlertsWorker>(), |_| {
        stream::channel(
            32,
            |mut output: cosmic::iced::futures::channel::mpsc::Sender<Event>| async move {
                let (cmd_tx, mut cmd_rx) = mpsc::channel::<Command>(16);
                let (internal_tx, mut internal_rx) = mpsc::channel::<Internal>(64);
                spawn_share_listener(internal_tx);

                if output.send(Event::Ready(cmd_tx)).await.is_err() {
                    return;
                }

                let mut watcher = Watcher::new();
                let mut last = LiveAlerts::default();
                let mut tick = tokio::time::interval(Duration::from_millis(750));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

                loop {
                    let snapshot = tokio::select! {
                        _ = tick.tick() => watcher.poll().await,
                        Some(cmd) = cmd_rx.recv() => {
                            let reply = match &cmd {
                                Command::MessageReply { reply_id, .. } => Some(reply_id.clone()),
                                _ => None,
                            };
                            let ok = watcher.run_command(cmd).await;
                            if let Some(id) = reply && output.send(Event::ReplyResult(id,ok)).await.is_err() {
                                return;
                            }
                            watcher.poll().await
                        }
                        Some(internal) = internal_rx.recv() => {
                            watcher.handle_internal(internal);
                            watcher.prune_transfers();
                            LiveAlerts { transfer: watcher.transfer(), ..last.clone() }
                        }
                    };

                    if snapshot == last && snapshot.timer.is_none() {
                        continue;
                    }
                    last = snapshot.clone();
                    if output.send(Event::Snapshot(snapshot)).await.is_err() {
                        return;
                    }
                }
            },
        )
    })
}

struct Watcher {
    phone_timer: Option<TimerAlert>,
    next_phone_check: Instant,
    session: Option<Connection>,
    system: Option<Connection>,
    transfers: HashMap<String, TransferAlert>,
    device_names: HashMap<String, String>,
}

impl Watcher {
    fn new() -> Self {
        Self {
            phone_timer: None,
            next_phone_check: Instant::now(),
            session: None,
            system: None,
            transfers: HashMap::new(),
            device_names: HashMap::new(),
        }
    }

    async fn session(&mut self) -> Option<&Connection> {
        if self.session.is_none() {
            self.session = connect_session().await;
        }
        self.session.as_ref()
    }

    async fn system(&mut self) -> Option<&Connection> {
        if self.system.is_none() {
            self.system = connect_system().await;
        }
        self.system.as_ref()
    }

    async fn poll(&mut self) -> LiveAlerts {
        self.prune_transfers();

        if Instant::now() >= self.next_phone_check {
            self.phone_timer = poll_phone_timer().await;
            self.next_phone_check = Instant::now() + Duration::from_secs(4);
        }
        let timer = match self
            .phone_timer
            .as_ref()
            .filter(|t| !t.remaining().is_zero())
        {
            Some(timer) => Some(timer.clone()),
            None => match self.session().await {
                Some(conn) => poll_timer(conn).await,
                None => None,
            },
        };
        let media = match self.session().await {
            Some(conn) => poll_media(conn).await,
            None => None,
        };
        let hotspot = match self.system().await {
            Some(conn) => poll_hotspot(conn).await,
            None => None,
        };
        let (message, names) = match self.session().await {
            Some(conn) => poll_messages(conn).await,
            None => (None, HashMap::new()),
        };
        if !names.is_empty() {
            self.device_names.extend(names);
        }

        LiveAlerts {
            timer,
            media,
            hotspot,
            transfer: self.transfer(),
            message,
        }
    }

    fn transfer(&self) -> Option<TransferAlert> {
        self.transfers
            .values()
            .filter(|transfer| transfer.state == TransferState::Active)
            .max_by_key(|transfer| transfer.started_at)
            .or_else(|| {
                self.transfers
                    .values()
                    .max_by_key(|transfer| transfer.finished_at.unwrap_or(transfer.started_at))
            })
            .cloned()
    }

    fn prune_transfers(&mut self) {
        let now = Instant::now();
        self.transfers.retain(|_, transfer| match transfer.state {
            TransferState::Active => true,
            TransferState::Done => transfer
                .finished_at
                .is_some_and(|at| now.duration_since(at) < TRANSFER_DONE_HOLD),
            TransferState::Failed => transfer
                .finished_at
                .is_some_and(|at| now.duration_since(at) < TRANSFER_FAIL_HOLD),
        });
    }

    fn handle_internal(&mut self, internal: Internal) {
        match internal {
            Internal::TransferStarted {
                device_id,
                transfer_id,
                file_name,
                total,
            } => {
                let device_name = self
                    .device_names
                    .get(&device_id)
                    .cloned()
                    .unwrap_or_else(|| device_id.clone());
                self.transfers.insert(
                    transfer_id.clone(),
                    TransferAlert {
                        transfer_id,
                        device_id,
                        device_name,
                        file_name,
                        transferred: 0,
                        total,
                        percent: 0,
                        state: TransferState::Active,
                        destination: None,
                        error: None,
                        started_at: Instant::now(),
                        finished_at: None,
                    },
                );
            }
            Internal::TransferProgress {
                device_id,
                transfer_id,
                transferred,
                total,
                percent,
            } => {
                let percent = if percent >= 0 {
                    percent.min(100)
                } else if total > 0 {
                    (u128::from(transferred.min(total)) * 100 / u128::from(total)) as i32
                } else {
                    0
                };
                if let Some(transfer) = self.transfers.get_mut(&transfer_id) {
                    transfer.transferred = transferred;
                    if total > 0 {
                        transfer.total = total;
                    }
                    transfer.percent = percent;
                } else {
                    let device_name = self
                        .device_names
                        .get(&device_id)
                        .cloned()
                        .unwrap_or_else(|| device_id.clone());
                    self.transfers.insert(
                        transfer_id.clone(),
                        TransferAlert {
                            transfer_id,
                            device_id,
                            device_name,
                            file_name: String::new(),
                            transferred,
                            total,
                            percent,
                            state: TransferState::Active,
                            destination: None,
                            error: None,
                            started_at: Instant::now(),
                            finished_at: None,
                        },
                    );
                }
            }
            Internal::TransferFinished {
                device_id,
                transfer_id,
                url,
            } => {
                if let Some(transfer) = self.transfers.get_mut(&transfer_id) {
                    transfer.state = TransferState::Done;
                    transfer.destination = Some(url);
                    transfer.percent = 100;
                    if transfer.total > 0 {
                        transfer.transferred = transfer.total;
                    }
                    transfer.finished_at = Some(Instant::now());
                } else {
                    let device_name = self
                        .device_names
                        .get(&device_id)
                        .cloned()
                        .unwrap_or_else(|| device_id.clone());
                    self.transfers.insert(
                        transfer_id.clone(),
                        TransferAlert {
                            transfer_id,
                            device_id,
                            device_name,
                            file_name: String::new(),
                            transferred: 0,
                            total: 0,
                            percent: 100,
                            state: TransferState::Done,
                            destination: Some(url),
                            error: None,
                            started_at: Instant::now(),
                            finished_at: Some(Instant::now()),
                        },
                    );
                }
            }
            Internal::TransferFailed {
                device_id,
                transfer_id,
                error,
            } => {
                if let Some(transfer) = self.transfers.get_mut(&transfer_id) {
                    transfer.state = TransferState::Failed;
                    transfer.error = Some(error);
                    transfer.finished_at = Some(Instant::now());
                } else {
                    let device_name = self
                        .device_names
                        .get(&device_id)
                        .cloned()
                        .unwrap_or_else(|| device_id.clone());
                    self.transfers.insert(
                        transfer_id.clone(),
                        TransferAlert {
                            transfer_id,
                            device_id,
                            device_name,
                            file_name: String::new(),
                            transferred: 0,
                            total: 0,
                            percent: 0,
                            state: TransferState::Failed,
                            destination: None,
                            error: Some(error),
                            started_at: Instant::now(),
                            finished_at: Some(Instant::now()),
                        },
                    );
                }
            }
        }
    }

    async fn run_command(&mut self, command: Command) -> bool {
        let result = match command {
            Command::StopTimer { unit_name } => match self.session().await {
                Some(conn) => conn
                    .call_method(
                        Some(SYSTEMD_SERVICE),
                        SYSTEMD_PATH,
                        Some("org.freedesktop.systemd1.Manager"),
                        "StopUnit",
                        &(unit_name.as_str(), "replace"),
                    )
                    .await
                    .map(|_| ()),
                None => return false,
            },
            Command::MediaPlayPause { player } => match self.session().await {
                Some(conn) => mpris_call(conn, &player, "PlayPause").await,
                None => return false,
            },
            Command::MediaNext { player } => match self.session().await {
                Some(conn) => mpris_call(conn, &player, "Next").await,
                None => return false,
            },
            Command::MediaPrevious { player } => match self.session().await {
                Some(conn) => mpris_call(conn, &player, "Previous").await,
                None => return false,
            },
            Command::MediaSeek {
                player,
                track_id,
                position_us,
            } => match self.session().await {
                Some(conn) => match ObjectPath::try_from(track_id.as_str()) {
                    Ok(track) => conn
                        .call_method(
                            Some(player.as_str()),
                            "/org/mpris/MediaPlayer2",
                            Some("org.mpris.MediaPlayer2.Player"),
                            "SetPosition",
                            &(track, position_us.max(0)),
                        )
                        .await
                        .map(|_| ()),
                    Err(err) => Err(zbus::Error::Failure(format!(
                        "invalid MPRIS track id: {err}"
                    ))),
                },
                None => return false,
            },
            Command::HotspotDeactivate { connection_path } => match self.system().await {
                Some(conn) => match OwnedObjectPath::try_from(connection_path.as_str()) {
                    Ok(path) => conn
                        .call_method(
                            Some(NM_SERVICE),
                            NM_PATH,
                            Some("org.freedesktop.NetworkManager"),
                            "DeactivateConnection",
                            &(path,),
                        )
                        .await
                        .map(|_| ()),
                    Err(err) => Err(zbus::Error::Failure(format!(
                        "invalid NetworkManager connection path: {err}"
                    ))),
                },
                None => return false,
            },
            Command::MessageReply {
                device_id,
                notif_id,
                reply_id,
                text,
            } => match self.session().await {
                Some(conn) => {
                    let path = kde_notification_path(&device_id, &notif_id);
                    let current = conn
                        .call_method(
                            Some(KDE_SERVICE),
                            path.as_str(),
                            Some("org.freedesktop.DBus.Properties"),
                            "Get",
                            &(
                                "org.kde.kdeconnect.device.notifications.notification",
                                "replyId",
                            ),
                        )
                        .await
                        .ok()
                        .and_then(|r| r.body().deserialize::<OwnedValue>().ok());
                    if value_string(current.as_ref()) != reply_id {
                        return false;
                    }
                    match conn
                        .call_method(
                            Some(KDE_SERVICE),
                            path.as_str(),
                            Some("org.kde.kdeconnect.device.notifications.notification"),
                            "sendReply",
                            &(text.as_str(),),
                        )
                        .await
                    {
                        Ok(_) => {
                            // Delivery succeeded even if the phone already cleared the notification.
                            let _ = conn
                                .call_method(
                                    Some(KDE_SERVICE),
                                    path.as_str(),
                                    Some("org.kde.kdeconnect.device.notifications.notification"),
                                    "dismiss",
                                    &(),
                                )
                                .await;
                            Ok(())
                        }
                        Err(err) => Err(err),
                    }
                }
                None => return false,
            },
            Command::MessageDismiss {
                device_id,
                notif_id,
            } => match self.session().await {
                Some(conn) => {
                    let path = kde_notification_path(&device_id, &notif_id);
                    conn.call_method(
                        Some(KDE_SERVICE),
                        path.as_str(),
                        Some("org.kde.kdeconnect.device.notifications.notification"),
                        "dismiss",
                        &(),
                    )
                    .await
                    .map(|_| ())
                }
                None => return false,
            },
        };

        if let Err(err) = result {
            warn!("Live alert action failed: {err}");
            return false;
        }
        true
    }
}

async fn mpris_call(conn: &Connection, player: &str, method: &str) -> zbus::Result<()> {
    conn.call_method(
        Some(player),
        "/org/mpris/MediaPlayer2",
        Some("org.mpris.MediaPlayer2.Player"),
        method,
        &(),
    )
    .await
    .map(|_| ())
}

async fn connect_session() -> Option<Connection> {
    match zbus::connection::Builder::session()
        .method_timeout(CONNECT_TIMEOUT)
        .build()
        .await
    {
        Ok(conn) => Some(conn),
        Err(err) => {
            debug!("Live alerts session D-Bus unavailable: {err}");
            None
        }
    }
}

async fn connect_system() -> Option<Connection> {
    match zbus::connection::Builder::system()
        .method_timeout(CONNECT_TIMEOUT)
        .build()
        .await
    {
        Ok(conn) => Some(conn),
        Err(err) => {
            debug!("Live alerts system D-Bus unavailable: {err}");
            None
        }
    }
}

fn kde_notification_path(device_id: &str, notif_id: &str) -> String {
    format!("/modules/kdeconnect/devices/{device_id}/notifications/{notif_id}")
}

fn spawn_share_listener(tx: Sender<Internal>) {
    tokio::spawn(async move {
        loop {
            let Some(conn) = connect_session().await else {
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            };
            let rule = MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .path_namespace("/modules/kdeconnect/devices")
                .build();
            let Ok(rule) = rule else {
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            };
            let Ok(mut stream) = MessageStream::for_match_rule(rule, &conn, None).await else {
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            };
            while let Some(message) = stream.next().await {
                let Ok(message) = message else {
                    continue;
                };
                let header = message.header();
                let Some(path) = header.path() else {
                    continue;
                };
                let Some((device_id, plugin)) = parse_device_signal_path(path.as_str()) else {
                    continue;
                };
                if plugin != "share" {
                    continue;
                }
                let Some(member) = header.member() else {
                    continue;
                };
                let internal = match member.as_str() {
                    "transferStarted" => message
                        .body()
                        .deserialize::<(String, String, u64)>()
                        .ok()
                        .map(
                            |(transfer_id, file_name, total)| Internal::TransferStarted {
                                device_id: device_id.to_string(),
                                transfer_id,
                                file_name,
                                total,
                            },
                        ),
                    "transferProgress" => message
                        .body()
                        .deserialize::<(String, u64, u64, i32)>()
                        .ok()
                        .map(|(transfer_id, transferred, total, percent)| {
                            Internal::TransferProgress {
                                device_id: device_id.to_string(),
                                transfer_id,
                                transferred,
                                total,
                                percent,
                            }
                        }),
                    "transferFinished" => {
                        message.body().deserialize::<(String, String)>().ok().map(
                            |(transfer_id, url)| Internal::TransferFinished {
                                device_id: device_id.to_string(),
                                transfer_id,
                                url,
                            },
                        )
                    }
                    "transferFailed" => message
                        .body()
                        .deserialize::<(String, i32, String)>()
                        .ok()
                        .map(|(transfer_id, _code, error)| Internal::TransferFailed {
                            device_id: device_id.to_string(),
                            transfer_id,
                            error,
                        }),
                    _ => None,
                };
                if let Some(internal) = internal
                    && tx.send(internal).await.is_err()
                {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    });
}

fn parse_device_signal_path(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("/modules/kdeconnect/devices/")?;
    let (device_id, tail) = rest.split_once('/')?;
    let plugin = tail.split('/').next()?;
    if device_id.is_empty() || plugin.is_empty() {
        return None;
    }
    Some((device_id, plugin))
}

fn value_string(value: Option<&OwnedValue>) -> String {
    value
        .and_then(|value| value.try_clone().ok())
        .and_then(|value| String::try_from(value).ok())
        .unwrap_or_default()
}

fn value_bool(value: Option<&OwnedValue>) -> bool {
    value
        .and_then(|value| value.try_clone().ok())
        .and_then(|value| bool::try_from(value).ok())
        .unwrap_or(false)
}

fn value_u32(value: Option<&OwnedValue>) -> Option<u32> {
    value
        .and_then(|value| value.try_clone().ok())
        .and_then(|value| u32::try_from(value).ok())
}

fn value_i64(value: Option<&OwnedValue>) -> Option<i64> {
    let value = value?.try_clone().ok()?;
    if let Ok(v) = i64::try_from(value.try_clone().ok()?) {
        return Some(v);
    }
    u64::try_from(value)
        .ok()
        .and_then(|v| i64::try_from(v).ok())
}

fn value_strings(value: Option<&OwnedValue>) -> Vec<String> {
    value
        .and_then(|value| value.try_clone().ok())
        .and_then(|value| Vec::<String>::try_from(value).ok())
        .unwrap_or_default()
}

fn value_owned_object_path(value: Option<&OwnedValue>) -> Option<OwnedObjectPath> {
    value
        .and_then(|value| value.try_clone().ok())
        .and_then(|value| OwnedObjectPath::try_from(value).ok())
}

fn value_map(value: Option<&OwnedValue>) -> HashMap<String, OwnedValue> {
    value
        .and_then(|value| value.try_clone().ok())
        .and_then(|value| HashMap::<String, OwnedValue>::try_from(value).ok())
        .unwrap_or_default()
}

// OnePlus Clock schedules the countdown on Android's elapsed-realtime clock.
// Compare timestamps from the same dump, independent of phone/desktop clock skew.
fn phone_remaining(dump: &str) -> Option<Duration> {
    let now: u64 = dump
        .lines()
        .find(|l| l.trim_start().starts_with("nowRTC="))?
        .split_whitespace()
        .find_map(|s| s.strip_prefix("nowELAPSED="))?
        .parse()
        .ok()?;
    dump.lines()
        .map(str::trim_start)
        .filter(|l| {
            l.starts_with("ELAPSED_WAKEUP #")
                && l.contains(" com.oneplus.deskclock}")
                && l.contains(" action oplus.intent.action.TIMER.ALERT ")
        })
        .filter_map(|l| {
            let end: u64 = l
                .split_once(" whenElapsed ")?
                .1
                .split_whitespace()
                .next()?
                .parse()
                .ok()?;
            end.checked_sub(now).filter(|ms| *ms > 0)
        })
        .min()
        .map(Duration::from_millis)
}

async fn poll_phone_timer() -> Option<TimerAlert> {
    // Never start the ADB server on a desktop that isn't already using it.
    tokio::net::TcpStream::connect("127.0.0.1:5037")
        .await
        .ok()?;
    let mut cmd = tokio::process::Command::new("/usr/bin/adb");
    cmd.kill_on_drop(true).args([
        "-d",
        "shell",
        "dumpsys alarm | grep -F -e 'nowELAPSED=' -e 'action oplus.intent.action.TIMER.ALERT '",
    ]);
    let started = Instant::now();
    let out = tokio::time::timeout(Duration::from_millis(900), cmd.output())
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let remaining = phone_remaining(std::str::from_utf8(&out.stdout).ok()?)?;
    let deadline = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .checked_add(remaining.saturating_sub(started.elapsed() / 2))?;
    Some(TimerAlert {
        unit_name: None,
        description: "OnePlus Clock".into(),
        next_elapse_unix_us: deadline.as_micros().try_into().ok()?,
    })
}

async fn poll_timer(conn: &Connection) -> Option<TimerAlert> {
    let reply = conn
        .call_method(
            Some(SYSTEMD_SERVICE),
            SYSTEMD_PATH,
            Some("org.freedesktop.systemd1.Manager"),
            "ListUnitsByPatterns",
            &(vec!["active"], vec!["countdown-*.timer", "timer-*.timer"]),
        )
        .await
        .ok()?;
    let units: Vec<(
        String,
        String,
        String,
        String,
        String,
        String,
        OwnedObjectPath,
        u32,
        String,
        OwnedObjectPath,
    )> = reply.body().deserialize().ok()?;

    let now_us = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0);

    let mut best: Option<TimerAlert> = None;
    for (
        name,
        description,
        _load,
        active,
        sub,
        _following,
        unit_path,
        _job,
        _job_type,
        _job_path,
    ) in units
    {
        if !name.ends_with(".timer") || active != "active" || sub != "waiting" {
            continue;
        }
        // Exclude installed maintenance schedules from the countdown controls.
        let Ok(reply) = conn
            .call_method(
                Some(SYSTEMD_SERVICE),
                unit_path.as_str(),
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &("org.freedesktop.systemd1.Unit", "Transient"),
            )
            .await
        else {
            continue;
        };
        if !reply
            .body()
            .deserialize::<OwnedValue>()
            .ok()
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false)
        {
            continue;
        }
        let reply = conn
            .call_method(
                Some(SYSTEMD_SERVICE),
                unit_path.as_str(),
                Some("org.freedesktop.DBus.Properties"),
                "GetAll",
                &("org.freedesktop.systemd1.Timer",),
            )
            .await
            .ok();
        let Some(reply) = reply else {
            continue;
        };
        let Ok(mut props) = reply.body().deserialize::<HashMap<String, OwnedValue>>() else {
            continue;
        };
        use rustix::time::{ClockId, clock_gettime};
        let clock = if value_bool(props.get("WakeSystem")) {
            ClockId::Boottime
        } else {
            ClockId::Monotonic
        };
        let ts = clock_gettime(clock);
        let mono_us = ts.tv_sec as u64 * 1_000_000 + ts.tv_nsec as u64 / 1000;
        let mut deadline = |key: &str, now| {
            let t = u64::try_from(props.remove(key)?).ok()?;
            if t == u64::MAX || t <= now {
                return None;
            }
            now_us.checked_add(t - now)
        };
        let Some(next_us) = [
            deadline("NextElapseUSecRealtime", now_us),
            deadline("NextElapseUSecMonotonic", mono_us),
        ]
        .into_iter()
        .flatten()
        .min() else {
            continue;
        };
        let replace = best
            .as_ref()
            .is_none_or(|current| next_us < current.next_elapse_unix_us);
        if replace {
            best = Some(TimerAlert {
                unit_name: Some(name.clone()),
                description: if description.trim().is_empty() {
                    name
                } else {
                    description
                },
                next_elapse_unix_us: next_us,
            });
        }
    }
    best
}

async fn poll_media(conn: &Connection) -> Option<MediaAlert> {
    let names = conn
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "ListNames",
            &(),
        )
        .await
        .ok()?;
    let names: Vec<String> = names.body().deserialize().ok()?;
    let mut fallback: Option<MediaAlert> = None;

    for name in names {
        if !name.starts_with("org.mpris.MediaPlayer2.") {
            continue;
        }
        let Ok(reply) = conn
            .call_method(
                Some(name.as_str()),
                "/org/mpris/MediaPlayer2",
                Some("org.freedesktop.DBus.Properties"),
                "GetAll",
                &("org.mpris.MediaPlayer2.Player",),
            )
            .await
        else {
            continue;
        };
        let Ok(props) = reply.body().deserialize::<HashMap<String, OwnedValue>>() else {
            continue;
        };
        let playback_status = value_string(props.get("PlaybackStatus"));
        let metadata = value_map(props.get("Metadata"));
        let title = value_string(metadata.get("xesam:title"));
        let artist = value_strings(metadata.get("xesam:artist")).join(", ");
        if !playback_status.eq_ignore_ascii_case("Playing")
            && !playback_status.eq_ignore_ascii_case("Paused")
        {
            continue;
        }
        let length_us = value_i64(metadata.get("mpris:length")).unwrap_or(0);
        let mut position_us = value_i64(props.get("Position")).unwrap_or(0);
        if !props.contains_key("Position") {
            if let Ok(reply) = conn
                .call_method(
                    Some(name.as_str()),
                    "/org/mpris/MediaPlayer2",
                    Some("org.freedesktop.DBus.Properties"),
                    "Get",
                    &("org.mpris.MediaPlayer2.Player", "Position"),
                )
                .await
                && let Ok(value) = reply.body().deserialize::<OwnedValue>()
                && let Ok(value) = i64::try_from(value)
            {
                position_us = value;
            }
        }
        let track_id = value_owned_object_path(metadata.get("mpris:trackid"))
            .map(|path| path.to_string())
            .unwrap_or_default();
        let alert = MediaAlert {
            can_toggle: value_bool(props.get(if playback_status == "Playing" {
                "CanPause"
            } else {
                "CanPlay"
            })),
            player: name,
            title,
            artist,
            playback_status,
            position_us: position_us.max(0),
            length_us: length_us.max(0),
            track_id,
            can_seek: value_bool(props.get("CanSeek")),
            can_next: value_bool(props.get("CanGoNext")),
            can_previous: value_bool(props.get("CanGoPrevious")),
        };
        if alert.is_playing() {
            return Some(alert);
        }
        if fallback.is_none() {
            fallback = Some(alert);
        }
    }
    fallback
}

async fn poll_hotspot(conn: &Connection) -> Option<HotspotAlert> {
    let reply = conn
        .call_method(
            Some(NM_SERVICE),
            NM_PATH,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.freedesktop.NetworkManager", "ActiveConnections"),
        )
        .await
        .ok()?;
    let value = reply.body().deserialize::<OwnedValue>().ok()?;
    let active_paths = Vec::<OwnedObjectPath>::try_from(value).ok()?;

    for path in active_paths {
        let Ok(reply) = conn
            .call_method(
                Some(NM_SERVICE),
                path.as_str(),
                Some("org.freedesktop.DBus.Properties"),
                "GetAll",
                &("org.freedesktop.NetworkManager.Connection.Active",),
            )
            .await
        else {
            continue;
        };
        let Ok(props) = reply.body().deserialize::<HashMap<String, OwnedValue>>() else {
            continue;
        };
        let connection_type = value_string(props.get("Type"));
        let state = value_u32(props.get("State")).unwrap_or(0);
        if connection_type != "802-11-wireless" || state != 2 {
            continue;
        }
        let Some(settings_path) = value_owned_object_path(props.get("Connection")) else {
            continue;
        };
        let Ok(reply) = conn
            .call_method(
                Some(NM_SERVICE),
                settings_path.as_str(),
                Some("org.freedesktop.NetworkManager.Settings.Connection"),
                "GetSettings",
                &(),
            )
            .await
        else {
            continue;
        };
        let Ok(settings) = reply
            .body()
            .deserialize::<HashMap<String, HashMap<String, OwnedValue>>>()
        else {
            continue;
        };
        let mode = value_string(
            settings
                .get("802-11-wireless")
                .and_then(|wireless| wireless.get("mode")),
        );
        if !mode.eq_ignore_ascii_case("ap") {
            continue;
        }
        let id = value_string(props.get("Id"));
        let ssid = settings
            .get("802-11-wireless")
            .and_then(|wireless| wireless.get("ssid"))
            .and_then(|value| value.try_clone().ok())
            .and_then(|value| Vec::<u8>::try_from(value).ok())
            .map(|bytes| String::from_utf8_lossy(&bytes).to_string())
            .unwrap_or_default();
        return Some(HotspotAlert {
            connection_path: path.to_string(),
            id: id.clone(),
            ssid: if ssid.is_empty() { id } else { ssid },
        });
    }
    None
}

async fn poll_messages(conn: &Connection) -> (Option<MessageAlert>, HashMap<String, String>) {
    let mut device_names = HashMap::new();
    let Ok(reply) = conn
        .call_method(
            Some(KDE_SERVICE),
            KDE_DAEMON_PATH,
            Some("org.kde.kdeconnect.daemon"),
            "devices",
            &(true, true),
        )
        .await
    else {
        return (None, device_names);
    };
    let Ok(devices) = reply.body().deserialize::<Vec<String>>() else {
        return (None, device_names);
    };

    let mut message = None;
    for device_id in devices {
        let device_name = match conn
            .call_method(
                Some(KDE_SERVICE),
                format!("/modules/kdeconnect/devices/{device_id}").as_str(),
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &("org.kde.kdeconnect.device", "name"),
            )
            .await
        {
            Ok(reply) => reply
                .body()
                .deserialize::<OwnedValue>()
                .ok()
                .map(|value| value_string(Some(&value)))
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| device_id.clone()),
            Err(_) => device_id.clone(),
        };
        device_names.insert(device_id.clone(), device_name.clone());

        let Ok(reply) = conn
            .call_method(
                Some(KDE_SERVICE),
                format!("/modules/kdeconnect/devices/{device_id}/notifications").as_str(),
                Some("org.kde.kdeconnect.device.notifications"),
                "activeNotifications",
                &(),
            )
            .await
        else {
            continue;
        };
        let Ok(ids) = reply.body().deserialize::<Vec<String>>() else {
            continue;
        };
        for notif_id in ids {
            let path = kde_notification_path(&device_id, &notif_id);
            let Ok(reply) = conn
                .call_method(
                    Some(KDE_SERVICE),
                    path.as_str(),
                    Some("org.freedesktop.DBus.Properties"),
                    "GetAll",
                    &("org.kde.kdeconnect.device.notifications.notification",),
                )
                .await
            else {
                continue;
            };
            let Ok(props) = reply.body().deserialize::<HashMap<String, OwnedValue>>() else {
                continue;
            };
            let reply_id = value_string(props.get("replyId"));
            if reply_id.trim().is_empty() {
                continue;
            }
            let title = value_string(props.get("title"));
            let text = value_string(props.get("text"));
            if title.trim().is_empty() && text.trim().is_empty() {
                continue;
            }
            message = Some(MessageAlert {
                device_id: device_id.clone(),
                device_name: device_name.clone(),
                notif_id: notif_id.clone(),
                app_name: value_string(props.get("appName")),
                title,
                text,
                reply_id,
            });
            break;
        }
        if message.is_some() {
            break;
        }
    }
    (message, device_names)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phone_countdown_uses_elapsed_time_and_ignores_other_alarms() {
        let dump = "nowRTC=123 nowELAPSED=100000
            ELAPSED_WAKEUP #1: Alarm{type 2 whenElapsed 132000 com.oneplus.deskclock} action change_state component null
            ELAPSED_WAKEUP #2: Alarm{type 2 origWhen 940000 whenElapsed 940000 com.oneplus.deskclock} uid 10000 whenElapsed 940000 windowLength 0 action oplus.intent.action.TIMER.ALERT component null";
        assert_eq!(phone_remaining(dump), Some(Duration::from_secs(840)));
        assert_eq!(phone_remaining(&dump.replace("940000", "99000")), None);
        assert_eq!(
            phone_remaining(&dump.replace("com.oneplus.deskclock", "other")),
            None
        );
    }

    #[test]
    fn share_paths_require_a_device_and_plugin() {
        assert_eq!(
            parse_device_signal_path("/modules/kdeconnect/devices/abc/share"),
            Some(("abc", "share"))
        );
        assert_eq!(
            parse_device_signal_path("/modules/kdeconnect/devices//share"),
            None
        );
        assert_eq!(
            parse_device_signal_path("/modules/kdeconnect/devices/abc"),
            None
        );
    }

    #[test]
    fn transfer_progress_completion_and_expiry() {
        let mut watcher = Watcher::new();
        watcher.handle_internal(Internal::TransferStarted {
            device_id: "abc".into(),
            transfer_id: "one".into(),
            file_name: "notes.txt".into(),
            total: 400,
        });
        watcher.handle_internal(Internal::TransferProgress {
            device_id: "abc".into(),
            transfer_id: "one".into(),
            transferred: 100,
            total: 400,
            percent: -1,
        });
        let active = watcher.transfer().unwrap();
        assert_eq!(active.percent, 25);
        assert_eq!(active.file_name, "notes.txt");
        watcher.handle_internal(Internal::TransferFinished {
            device_id: "abc".into(),
            transfer_id: "one".into(),
            url: String::new(),
        });
        watcher.prune_transfers();
        let done = watcher.transfer().unwrap();
        assert_eq!(done.state, TransferState::Done);
        assert_eq!(done.percent, 100);
        watcher.transfers.get_mut("one").unwrap().finished_at =
            Some(Instant::now() - TRANSFER_DONE_HOLD);
        watcher.prune_transfers();
        assert!(watcher.transfer().is_none());
    }

    #[tokio::test]
    #[ignore = "requires a running desktop with user and system D-Bus"]
    async fn desktop_sources() {
        let mut watcher = Watcher::new();
        assert!(watcher.session().await.is_some());
        assert!(watcher.system().await.is_some());
        let alerts = watcher.poll().await;
        println!(
            "Live sources: {:?}, reachable devices: {}",
            alerts.kinds(),
            watcher.device_names.len()
        );
        if let Some(timer) = alerts.timer {
            println!(
                "{}: {} ms remaining",
                timer.description,
                timer.remaining().as_millis()
            );
            if let Some(unit) = &timer.unit_name {
                assert!(unit.ends_with(".timer"));
            }
            assert!(!timer.remaining().is_zero());
        }
    }
}
