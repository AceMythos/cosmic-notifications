#[cfg(feature = "image")]
pub mod image;
#[cfg(feature = "image")]
pub use image::*;

pub mod markup;

use cosmic::widget::{Icon, icon};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap, convert::Infallible, fmt, path::PathBuf, str::FromStr, time::SystemTime,
};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Notification {
    pub id: u32,
    pub app_name: String,
    pub app_icon: String,
    pub summary: String,
    pub body: String,
    pub actions: Vec<(ActionId, String)>,
    pub hints: Vec<Hint>,
    pub expire_timeout: i32,
    pub time: SystemTime,
}

impl Notification {
    #[allow(clippy::too_many_arguments)]
    #[cfg(feature = "zbus_notifications")]
    pub fn new(
        app_name: &str,
        id: u32,
        app_icon: &str,
        summary: &str,
        body: &str,
        actions: Vec<&str>,
        hints: HashMap<&str, zbus::zvariant::Value<'_>>,
        expire_timeout: i32,
    ) -> Self {
        let actions = actions
            .chunks_exact(2)
            .map(|a| (a[0].parse().unwrap(), a[1].to_string()))
            .collect();

        let hints = hints
            .into_iter()
            .filter_map(|(k, v)| match k {
                "action-icons" => bool::try_from(v).map(Hint::ActionIcons).ok(),
                "category" => String::try_from(v).map(Hint::Category).ok(),
                "desktop-entry" => String::try_from(v).map(Hint::DesktopEntry).ok(),
                "resident" => bool::try_from(v).map(Hint::Resident).ok(),
                "sound-file" => String::try_from(v)
                    .map(|s| Hint::SoundFile(PathBuf::from(s)))
                    .ok(),
                "sound-name" => String::try_from(v).map(Hint::SoundName).ok(),
                "suppress-sound" => bool::try_from(v).map(Hint::SuppressSound).ok(),
                "transient" => bool::try_from(v).map(Hint::Transient).ok(),
                "x" => i32::try_from(v).map(Hint::X).ok(),
                "y" => i32::try_from(v).map(Hint::Y).ok(),
                "urgency" => u8::try_from(v).map(Hint::Urgency).ok(),
                "value" | "x-cosmic-progress" => value_as_f64(&v).map(|value| {
                    Hint::Progress(value.clamp(0.0, 100.0).round() as u8)
                }),
                "ongoing" | "x-cosmic-ongoing" => bool::try_from(v).map(Hint::Ongoing).ok(),
                "x-kde-reply-placeholder-text" => {
                    String::try_from(v).map(Hint::ReplyPlaceholder).ok()
                }
                "x-kde-reply-submit-button-text" => {
                    String::try_from(v).map(Hint::ReplySubmitText).ok()
                }
                "x-kde-reply-submit-button-icon-name" => {
                    String::try_from(v).map(Hint::ReplySubmitIcon).ok()
                }
                "image-path" | "image_path" => String::try_from(v).ok().map(|s| {
                    Hint::Image(
                        url::Url::parse(&s)
                            .ok()
                            .and_then(|u| u.to_file_path().ok())
                            .map_or(Image::Name(s), Image::File),
                    )
                }),
                "image-data" | "image_data" | "icon_data" => match v {
                    zbus::zvariant::Value::Structure(v) => match ImageData::try_from(v) {
                        Ok(mut image) => Some({
                            image = image.into_rgba();
                            Hint::Image(Image::Data {
                                width: image.width,
                                height: image.height,
                                data: image.data,
                            })
                        }),
                        Err(err) => {
                            tracing::warn!("Invalid image data: {}", err);
                            None
                        }
                    },
                    _ => {
                        tracing::warn!("Invalid value for hint: {}", k);
                        None
                    }
                },
                _ => {
                    tracing::warn!("Unknown hint: {}", k);
                    None
                }
            })
            .collect();

        Notification {
            id,
            app_name: app_name.to_string(),
            app_icon: app_icon.to_string(),
            summary: summary.to_string(),
            body: body.to_string(),
            actions,
            hints,
            expire_timeout,
            time: SystemTime::now(),
        }
    }

    pub fn transient(&self) -> bool {
        self.hints.contains(&Hint::Transient(true))
    }

    pub fn category(&self) -> Option<&str> {
        self.hints.iter().find_map(|h| match h {
            Hint::Category(s) => Some(s.as_str()),
            _ => None,
        })
    }

    pub fn desktop_entry(&self) -> Option<&str> {
        self.hints.iter().find_map(|h| match h {
            Hint::DesktopEntry(s) => Some(s.as_str()),
            _ => None,
        })
    }

    pub fn urgency(&self) -> u8 {
        self.hints
            .iter()
            .find_map(|h| match h {
                Hint::Urgency(u) => Some(*u),
                _ => None,
            })
            .unwrap_or(1)
    }

    pub fn image(&self) -> Option<&Image> {
        self.hints.iter().find_map(|h| match h {
            Hint::Image(i) => Some(i),
            _ => None,
        })
    }

    pub fn notification_icon(&self) -> Option<Icon> {
        match self.image() {
            Some(Image::File(path)) => Some(icon::from_path(PathBuf::from(path)).icon()),
            Some(Image::Name(name)) => Some(icon::from_name(name.as_str()).icon()),
            Some(Image::Data {
                width,
                height,
                data,
            }) => Some(icon::from_raster_pixels(*width, *height, data.clone()).icon()),
            None => {
                if !self.app_icon.is_empty() {
                    // Handle file:// URLs in app_icon
                    if self.app_icon.starts_with("file://")
                        && let Ok(url) = url::Url::parse(&self.app_icon)
                        && let Ok(path) = url.to_file_path()
                    {
                        return Some(icon::from_path(path).icon());
                    }
                    // Otherwise treat as icon name
                    Some(icon::from_name(self.app_icon.as_str()).icon())
                } else {
                    None
                }
            }
        }
    }

    pub fn duration_since(&self) -> Option<std::time::Duration> {
        SystemTime::now().duration_since(self.time).ok()
    }

    pub fn has_inline_reply(&self) -> bool {
        self.inline_reply_label().is_some()
    }

    pub fn inline_reply_label(&self) -> Option<&str> {
        self.actions.iter().find_map(|(id, label)| match id {
            ActionId::Custom(key) if key == "inline-reply" => Some(label.as_str()),
            _ => None,
        })
    }

    pub fn resident(&self) -> bool {
        self.hints
            .iter()
            .any(|h| matches!(h, Hint::Resident(true)))
    }

    pub fn reply_placeholder(&self) -> Option<&str> {
        self.hints.iter().find_map(|h| match h {
            Hint::ReplyPlaceholder(s) => Some(s.as_str()),
            _ => None,
        })
    }

    pub fn reply_submit_text(&self) -> Option<&str> {
        self.hints.iter().find_map(|h| match h {
            Hint::ReplySubmitText(s) => Some(s.as_str()),
            _ => None,
        })
    }

    pub fn reply_submit_icon(&self) -> Option<&str> {
        self.hints.iter().find_map(|h| match h {
            Hint::ReplySubmitIcon(s) => Some(s.as_str()),
            _ => None,
        })
    }

    pub fn progress(&self) -> Option<u8> {
        self.hints.iter().find_map(|h| match h {
            Hint::Progress(p) => Some(*p),
            _ => None,
        })
    }

    pub fn ongoing_hint(&self) -> bool {
        self.hints
            .iter()
            .any(|h| matches!(h, Hint::Ongoing(true)))
    }

    /// Stable per-app identity used for allow/block rules.
    pub fn app_key(&self) -> String {
        let raw = self
            .desktop_entry()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.app_name.trim());
        if raw.is_empty() {
            "unknown".to_string()
        } else {
            raw.to_lowercase()
        }
    }

    /// Human-readable app name for app lists.
    pub fn app_display_name(&self) -> String {
        let name = self.app_name.trim();
        if !name.is_empty() {
            return name.to_string();
        }
        if let Some(entry) = self.desktop_entry().map(str::trim).filter(|s| !s.is_empty()) {
            return entry.to_string();
        }
        "Unknown app".to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AppInfo {
    pub key: String,
    pub name: String,
    pub icon: String,
}

#[cfg(feature = "zbus_notifications")]
fn value_as_f64(value: &zbus::zvariant::Value<'_>) -> Option<f64> {
    use zbus::zvariant::Value;
    Some(match value {
        Value::U8(v) => f64::from(*v),
        Value::I16(v) => f64::from(*v),
        Value::U16(v) => f64::from(*v),
        Value::I32(v) => f64::from(*v),
        Value::U32(v) => f64::from(*v),
        Value::I64(v) => *v as f64,
        Value::U64(v) => *v as f64,
        Value::F64(v) => *v,
        _ => return None,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ActionId {
    Default,
    Custom(String),
}

impl fmt::Display for ActionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ActionId::Default => write!(f, "default"),
            ActionId::Custom(value) => write!(f, "{}", value),
        }
    }
}

impl FromStr for ActionId {
    type Err = Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "default" => ActionId::Default,
            s => ActionId::Custom(s.to_string()),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Hint {
    ActionIcons(bool),
    Category(String),
    DesktopEntry(String),
    Image(Image),
    IconData(Vec<u8>),
    Resident(bool),
    SoundFile(PathBuf),
    SoundName(String),
    SuppressSound(bool),
    Transient(bool),
    Urgency(u8),
    X(i32),
    Y(i32),
    /// Progress percentage, 0-100.
    Progress(u8),
    Ongoing(bool),
    ReplyPlaceholder(String),
    ReplySubmitText(String),
    ReplySubmitIcon(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]

pub enum Image {
    Name(String),
    File(PathBuf),
    /// RGBA
    Data {
        width: u32,
        height: u32,
        data: Vec<u8>,
    },
}

#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CloseReason {
    Expired = 1,
    Dismissed = 2,
    CloseNotification = 3,
    Undefined = 4,
}

pub const MAX_POPUPS: usize = 3;
pub const MAX_HISTORY: usize = 200;
pub const DEFAULT_POPUP_TIMEOUT_SECS: u32 = 8;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NotificationRecord {
    pub notification: Notification,
    pub read: bool,
    /// Whether this notification replaced an existing entry and is still unread.
    pub updated: bool,
    pub reply_text: Option<String>,
    /// Progress percentage, 0-100.
    pub progress: Option<u8>,
    pub ongoing: bool,
}

impl NotificationRecord {
    pub fn new(notification: Notification) -> Self {
        let progress = notification.progress();
        let ongoing = notification.ongoing_hint() || progress.is_some();
        Self {
            notification,
            read: ongoing,
            updated: false,
            reply_text: None,
            progress,
            ongoing,
        }
    }

    pub fn id(&self) -> u32 {
        self.notification.id
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppletState {
    pub do_not_disturb: bool,
    pub show_popups: bool,
    pub popup_timeout: u32,
    pub keep_history: bool,
    #[serde(default)]
    pub blocked_apps: Vec<String>,
    #[serde(default)]
    pub apps: Vec<AppInfo>,
    pub notifications: Vec<NotificationRecord>,
}

impl Default for AppletState {
    fn default() -> Self {
        Self {
            do_not_disturb: false,
            show_popups: true,
            popup_timeout: DEFAULT_POPUP_TIMEOUT_SECS,
            keep_history: true,
            blocked_apps: Vec::new(),
            apps: Vec::new(),
            notifications: Vec::new(),
        }
    }
}

impl AppletState {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    pub fn from_json(json: &str) -> Option<Self> {
        serde_json::from_str(json).ok()
    }
}
