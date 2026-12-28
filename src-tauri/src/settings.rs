use std::{collections::HashMap, env::consts::OS};

use anyhow::{Context, Result};
use directories::UserDirs;

use crate::{
    sql,
    types::{Settings, XmltvSourceStatus},
};

pub const MPV_PARAMS: &str = "mpvParams";
pub const USE_STREAM_CACHING: &str = "useStreamingCaching";
pub const RECORDING_PATH: &str = "recordingPath";
pub const DEFAULT_VIEW: &str = "defaultView";
pub const VOLUME: &str = "volume";
pub const REFRESH_ON_START: &str = "refreshOnStart";
pub const RESTREAM_PORT: &str = "restreamPort";
pub const ENABLE_TRAY_ICON: &str = "enableTrayIcon";
pub const ZOOM: &str = "zoom";
pub const DEFAULT_SORT: &str = "defaultSort";
pub const ENABLE_HWDEC: &str = "enableHWDEC";
pub const ALWAYS_ASK_SAVE: &str = "alwaysAskSave";
pub const ENABLE_GPU: &str = "enableGPU";
pub const PREFERRED_SUBTITLE_LANGUAGE: &str = "preferredSubtitleLanguage";
pub const PREFERRED_AUDIO_LANGUAGE: &str = "preferredAudioLanguage";
pub const THEME: &str = "theme";
pub const ACCENT_COLOR: &str = "accentColor";
pub const USE_EXTERNAL_PLAYER: &str = "useExternalPlayer";
pub const EXTERNAL_PLAYER_PATH: &str = "externalPlayerPath";
pub const EXTERNAL_PLAYER_ARGS: &str = "externalPlayerArgs";
pub const PLAYER_UI: &str = "playerUi";
pub const NORMALIZE_VOLUME: &str = "normalizeVolume";
pub const AUTO_REFRESH_HOURS: &str = "autoRefreshHours";
pub const LANGUAGE: &str = "language";
pub const SHOW_CHANNEL_SOURCE: &str = "showChannelSource";
pub const AUTO_UPDATE: &str = "autoUpdate";
pub const MPV_DEBUG_LOG: &str = "mpvDebugLog";
pub const XMLTV_SOURCES: &str = "xmltvSources";
pub const XMLTV_LAST_UPDATED: &str = "xmltvLastUpdated";
pub const XMLTV_STATUS: &str = "xmltvStatus";
pub const COUNTRY_PREFIX: &str = "countryPrefix";
pub const AUTO_FALLBACK: &str = "autoFallback";
pub const REMINDER_LEAD_MINUTES: &str = "reminderLeadMinutes";
const RECORDING_LEAD_MINUTES: &str = "recordingLeadMinutes";
const RECORDING_TRAIL_MINUTES: &str = "recordingTrailMinutes";
/// Programmes rarely start and end on time: how much more is recorded.
const DEFAULT_RECORDING_LEAD: u16 = 2;
const DEFAULT_RECORDING_TRAIL: u16 = 5;
const MAX_RECORDING_PADDING: u16 = 60;
/// Reminders fire at most this long before the programme.
pub const MAX_REMINDER_LEAD_MINUTES: u16 = 60;

/// Per-source results of the last XMLTV refresh, keyed by URL.
pub fn get_xmltv_status() -> Result<HashMap<String, XmltvSourceStatus>> {
    let map = sql::get_settings()?;
    Ok(map
        .get(XMLTV_STATUS)
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_default())
}

pub fn set_xmltv_status(status: &HashMap<String, XmltvSourceStatus>) -> Result<()> {
    let mut map: HashMap<String, Option<String>> = HashMap::with_capacity(1);
    map.insert(
        XMLTV_STATUS.to_string(),
        Some(serde_json::to_string(status)?),
    );
    sql::update_settings(map)?;
    Ok(())
}

/// Unix seconds of the last XMLTV refresh that loaded at least one source.
pub fn get_xmltv_last_updated() -> Result<Option<i64>> {
    Ok(sql::get_settings()?
        .get(XMLTV_LAST_UPDATED)
        .and_then(|s| s.parse().ok()))
}

pub fn set_xmltv_last_updated(timestamp: i64) -> Result<()> {
    let mut map: HashMap<String, Option<String>> = HashMap::with_capacity(1);
    map.insert(XMLTV_LAST_UPDATED.to_string(), Some(timestamp.to_string()));
    sql::update_settings(map)?;
    Ok(())
}

/// XMLTV EPG source URLs, stored as a JSON array string in the settings table.
pub fn get_xmltv_sources() -> Result<Vec<String>> {
    let map = sql::get_settings()?;
    match map.get(XMLTV_SOURCES) {
        Some(raw) if !raw.is_empty() => Ok(serde_json::from_str(raw).unwrap_or_default()),
        _ => Ok(Vec::new()),
    }
}

pub fn set_xmltv_sources(urls: Vec<String>) -> Result<()> {
    let cleaned: Vec<String> = urls
        .into_iter()
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty())
        .collect();
    let value = serde_json::to_string(&cleaned)?;
    let mut map: HashMap<String, Option<String>> = HashMap::with_capacity(1);
    map.insert(XMLTV_SOURCES.to_string(), Some(value));
    sql::update_settings(map)?;
    Ok(())
}

pub fn get_settings() -> Result<Settings> {
    let map = sql::get_settings()?;
    let settings = Settings {
        mpv_params: map.get(MPV_PARAMS).map(|s| s.to_string()),
        recording_path: map.get(RECORDING_PATH).map(|s| s.to_string()),
        use_stream_caching: map.get(USE_STREAM_CACHING).and_then(|s| s.parse().ok()),
        default_view: map.get(DEFAULT_VIEW).and_then(|s| s.parse().ok()),
        volume: map.get(VOLUME).and_then(|s| s.parse().ok()),
        refresh_on_start: map.get(REFRESH_ON_START).and_then(|s| s.parse().ok()),
        restream_port: map.get(RESTREAM_PORT).and_then(|s| s.parse().ok()),
        enable_tray_icon: if OS == "linux" {
            Some(false)
        } else {
            map.get(ENABLE_TRAY_ICON).and_then(|s| s.parse().ok())
        },
        zoom: map.get(ZOOM).and_then(|s| s.parse().ok()),
        default_sort: map.get(DEFAULT_SORT).and_then(|s| s.parse().ok()),
        enable_hwdec: map.get(ENABLE_HWDEC).and_then(|s| s.parse().ok()),
        always_ask_save: map.get(ALWAYS_ASK_SAVE).and_then(|s| s.parse().ok()),
        enable_gpu: map.get(ENABLE_GPU).and_then(|s| s.parse().ok()),
        preferred_subtitle_language: map.get(PREFERRED_SUBTITLE_LANGUAGE).map(|s| s.to_string()),
        preferred_audio_language: map.get(PREFERRED_AUDIO_LANGUAGE).map(|s| s.to_string()),
        theme: map.get(THEME).map(|s| s.to_string()),
        accent_color: map.get(ACCENT_COLOR).map(|s| s.to_string()),
        use_external_player: map.get(USE_EXTERNAL_PLAYER).and_then(|s| s.parse().ok()),
        external_player_path: map.get(EXTERNAL_PLAYER_PATH).map(|s| s.to_string()),
        external_player_args: map.get(EXTERNAL_PLAYER_ARGS).map(|s| s.to_string()),
        player_ui: map.get(PLAYER_UI).map(|s| s.to_string()),
        normalize_volume: map.get(NORMALIZE_VOLUME).and_then(|s| s.parse().ok()),
        auto_refresh_hours: map.get(AUTO_REFRESH_HOURS).and_then(|s| s.parse().ok()),
        language: map.get(LANGUAGE).map(|s| s.to_string()),
        show_channel_source: map.get(SHOW_CHANNEL_SOURCE).and_then(|s| s.parse().ok()),
        auto_update: map.get(AUTO_UPDATE).and_then(|s| s.parse().ok()),
        mpv_debug_log: map.get(MPV_DEBUG_LOG).and_then(|s| s.parse().ok()),
        country_prefix: map.get(COUNTRY_PREFIX).map(|s| s.to_string()),
        auto_fallback: map.get(AUTO_FALLBACK).and_then(|s| s.parse().ok()),
        reminder_lead_minutes: map.get(REMINDER_LEAD_MINUTES).and_then(|s| s.parse().ok()),
        recording_lead_minutes: map.get(RECORDING_LEAD_MINUTES).and_then(|s| s.parse().ok()),
        recording_trail_minutes: map
            .get(RECORDING_TRAIL_MINUTES)
            .and_then(|s| s.parse().ok()),
    };
    Ok(settings)
}

pub fn update_settings(settings: Settings) -> Result<()> {
    let mut map: HashMap<String, Option<String>> = HashMap::with_capacity(13);

    map.insert(MPV_PARAMS.to_string(), settings.mpv_params);
    map.insert(
        PREFERRED_SUBTITLE_LANGUAGE.to_string(),
        settings.preferred_subtitle_language,
    );
    map.insert(
        PREFERRED_AUDIO_LANGUAGE.to_string(),
        settings.preferred_audio_language,
    );
    map.insert(
        EXTERNAL_PLAYER_PATH.to_string(),
        settings.external_player_path,
    );
    map.insert(
        EXTERNAL_PLAYER_ARGS.to_string(),
        settings.external_player_args,
    );
    map.insert(LANGUAGE.to_string(), settings.language);

    if let Some(theme) = settings.theme {
        map.insert(THEME.to_string(), Some(theme));
    }
    if let Some(accent_color) = settings.accent_color {
        map.insert(ACCENT_COLOR.to_string(), Some(accent_color));
    }

    if let Some(recording_path) = settings.recording_path {
        map.insert(RECORDING_PATH.to_string(), Some(recording_path));
    }
    if let Some(use_stream_caching) = settings.use_stream_caching {
        map.insert(
            USE_STREAM_CACHING.to_string(),
            Some(use_stream_caching.to_string()),
        );
    }
    if let Some(default_view) = settings.default_view {
        map.insert(DEFAULT_VIEW.to_string(), Some(default_view.to_string()));
    }
    if let Some(volume) = settings.volume {
        map.insert(VOLUME.to_string(), Some(volume.to_string()));
    }
    if let Some(refresh_on_start) = settings.refresh_on_start {
        map.insert(
            REFRESH_ON_START.to_string(),
            Some(refresh_on_start.to_string()),
        );
    }
    if let Some(port) = settings.restream_port {
        map.insert(RESTREAM_PORT.to_string(), Some(port.to_string()));
    }
    if let Some(enable_tray) = settings.enable_tray_icon {
        map.insert(ENABLE_TRAY_ICON.to_string(), Some(enable_tray.to_string()));
    }
    if let Some(zoom) = settings.zoom {
        map.insert(ZOOM.to_string(), Some(zoom.to_string()));
    }
    if let Some(sort) = settings.default_sort {
        map.insert(DEFAULT_SORT.to_string(), Some(sort.to_string()));
    }
    if let Some(hwdec) = settings.enable_hwdec {
        map.insert(ENABLE_HWDEC.to_string(), Some(hwdec.to_string()));
    }
    if let Some(save) = settings.always_ask_save {
        map.insert(ALWAYS_ASK_SAVE.to_string(), Some(save.to_string()));
    }
    if let Some(gpu) = settings.enable_gpu {
        map.insert(ENABLE_GPU.to_string(), Some(gpu.to_string()));
    }
    if let Some(use_external_player) = settings.use_external_player {
        map.insert(
            USE_EXTERNAL_PLAYER.to_string(),
            Some(use_external_player.to_string()),
        );
    }
    if let Some(auto_fallback) = settings.auto_fallback {
        map.insert(AUTO_FALLBACK.to_string(), Some(auto_fallback.to_string()));
    }
    if let Some(minutes) = settings.reminder_lead_minutes {
        let minutes = minutes.min(MAX_REMINDER_LEAD_MINUTES);
        map.insert(REMINDER_LEAD_MINUTES.to_string(), Some(minutes.to_string()));
    }
    for (key, minutes) in [
        (RECORDING_LEAD_MINUTES, settings.recording_lead_minutes),
        (RECORDING_TRAIL_MINUTES, settings.recording_trail_minutes),
    ] {
        if let Some(minutes) = minutes {
            let minutes = minutes.min(MAX_RECORDING_PADDING);
            map.insert(key.to_string(), Some(minutes.to_string()));
        }
    }
    if let Some(country_prefix) = settings.country_prefix {
        map.insert(COUNTRY_PREFIX.to_string(), Some(country_prefix));
    }
    if let Some(player_ui) = settings.player_ui {
        map.insert(PLAYER_UI.to_string(), Some(player_ui));
    }
    if let Some(normalize_volume) = settings.normalize_volume {
        map.insert(
            NORMALIZE_VOLUME.to_string(),
            Some(normalize_volume.to_string()),
        );
    }
    if let Some(auto_refresh_hours) = settings.auto_refresh_hours {
        map.insert(
            AUTO_REFRESH_HOURS.to_string(),
            Some(auto_refresh_hours.to_string()),
        );
    }
    if let Some(show_channel_source) = settings.show_channel_source {
        map.insert(
            SHOW_CHANNEL_SOURCE.to_string(),
            Some(show_channel_source.to_string()),
        );
    }
    if let Some(auto_update) = settings.auto_update {
        map.insert(AUTO_UPDATE.to_string(), Some(auto_update.to_string()));
    }
    if let Some(mpv_debug_log) = settings.mpv_debug_log {
        map.insert(MPV_DEBUG_LOG.to_string(), Some(mpv_debug_log.to_string()));
    }
    sql::update_settings(map)?;
    Ok(())
}

/// Seconds recorded before and after a scheduled programme.
pub fn get_recording_padding() -> (i64, i64) {
    let settings = get_settings().unwrap_or_default();
    let seconds = |minutes: Option<u16>, default: u16| {
        i64::from(minutes.unwrap_or(default).min(MAX_RECORDING_PADDING)) * 60
    };
    (
        seconds(settings.recording_lead_minutes, DEFAULT_RECORDING_LEAD),
        seconds(settings.recording_trail_minutes, DEFAULT_RECORDING_TRAIL),
    )
}

pub fn get_default_record_path() -> Result<String> {
    let user_dirs = UserDirs::new().context("Failed to get user dirs")?;
    let mut path = user_dirs
        .video_dir()
        .context("No videos dir in ~, please set a recording path in Settings")?
        .to_owned();
    path.push("streameoIPTV");
    std::fs::create_dir_all(&path)?;
    Ok(path.to_string_lossy().to_string())
}
