use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Language {
    #[default]
    ZhCn,
    En,
}

impl Language {
    pub fn text<'a>(self, chinese: &'a str, english: &'a str) -> &'a str {
        match self {
            Self::ZhCn => chinese,
            Self::En => english,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
}

fn deserialize_font<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let saved = Option::<String>::deserialize(deserializer)?;
    Ok(match saved.as_deref() {
        Some("default") => None,
        Some("inter") => Some("Inter".into()),
        Some("segoe_ui") => Some("Segoe UI".into()),
        Some("noto_sans_sc") => Some("Noto Sans SC".into()),
        Some("microsoft_yahei" | "microsoft_yahei_ui") => Some("Microsoft YaHei".into()),
        Some("source_han_sans_cn") => Some("Source Han Sans CN".into()),
        Some("sim_sun") => Some("SimSun".into()),
        _ => saved,
    })
}

pub const ZOOM_LEVELS: [u16; 6] = [80, 90, 100, 110, 125, 150];
pub(crate) const FILE_OFFER_TIMEOUTS: [u16; 5] = [60, 120, 300, 600, 1800];
pub(crate) const DEFAULT_FILE_OFFER_TIMEOUT: u16 = FILE_OFFER_TIMEOUTS[0];

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct Preferences {
    pub language: Language,
    pub theme: Theme,
    #[serde(deserialize_with = "deserialize_font")]
    pub font: Option<String>,
    pub zoom: u16,
    pub silent_start: bool,
    pub clipboard: bool,
    pub keep_send_draft: bool,
    pub file_offer_timeout_secs: u16,
    pub auto_save_received: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            language: Language::default(),
            theme: Theme::default(),
            font: None,
            zoom: 100,
            silent_start: false,
            clipboard: false,
            keep_send_draft: false,
            file_offer_timeout_secs: DEFAULT_FILE_OFFER_TIMEOUT,
            auto_save_received: false,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum PreferenceChange {
    Language(Language),
    Theme(Theme),
    Font(Option<String>),
    Zoom(u16),
    SilentStart(bool),
    Clipboard(bool),
    KeepSendDraft(bool),
    FileOfferTimeoutSecs(u16),
    AutoSaveReceived(bool),
}

#[cfg(test)]
mod tests {
    use super::Preferences;

    #[test]
    fn preserves_preferences_when_loading_old_font_values() {
        for (old, expected) in [
            (r#""default""#, None),
            (r#""microsoft_yahei_ui""#, Some("Microsoft YaHei")),
            (r#""noto_sans_sc""#, Some("Noto Sans SC")),
            (r#""Installed Family""#, Some("Installed Family")),
            ("null", None),
        ] {
            let preferences: Preferences =
                serde_json::from_str(&format!(r#"{{"font":{old},"zoom":125}}"#)).unwrap();
            assert_eq!(preferences.font.as_deref(), expected);
            assert_eq!(preferences.zoom, 125);
        }
        let preferences: Preferences = serde_json::from_str("{}").unwrap();
        assert!(preferences.font.is_none());
    }
}
