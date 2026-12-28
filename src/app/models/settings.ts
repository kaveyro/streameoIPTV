export class Settings {
  recording_path?: string;
  use_stream_caching?: boolean;
  mpv_params?: string;
  default_view?: number;
  volume?: number;
  refresh_on_start?: boolean;
  restream_port?: number;
  enable_tray_icon?: boolean;
  zoom?: number;
  default_sort?: number;
  enable_hwdec?: boolean;
  always_ask_save?: boolean;
  enable_gpu?: boolean;
  preferred_subtitle_language?: string;
  preferred_audio_language?: string;
  theme?: string;
  accent_color?: string;
  use_external_player?: boolean;
  external_player_path?: string;
  external_player_args?: string;
  player_ui?: string;
  normalize_volume?: boolean;
  auto_refresh_hours?: number;
  language?: string;
  show_channel_source?: boolean;
  auto_update?: boolean;
  mpv_debug_log?: boolean;
  /// "show" | "hide" | "badge", see country-prefix.ts.
  country_prefix?: string;
  /// Switch to another feed of the same channel when a live stream fails;
  /// unset means on (memory.AutoFallback mirrors it).
  auto_fallback?: boolean;
  /// Minutes before the programme starts that a reminder fires (0-60,
  /// unset means 0: at the start).
  reminder_lead_minutes?: number;
  /// Minutes a scheduled recording starts before and ends after the
  /// programme (0-60; unset means 2 and 5).
  recording_lead_minutes?: number;
  recording_trail_minutes?: number;
}
