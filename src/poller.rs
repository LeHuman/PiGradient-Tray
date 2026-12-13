use chrono::Utc;
use eframe::egui;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::Notify;

use crate::config::{AppSettings, load_settings};
use crate::constants::{
    BACKOFF_INITIAL_SECS, BACKOFF_MAX_SECS, BACKOFF_MED_SECS, HISTORY_INTERVAL_SECS,
    HISTORY_STALE_MS, HISTORY_WINDOW_SECS, HTTP_TIMEOUT_SECS, MAX_IDLE_POLL_SECONDS,
    MIN_IDLE_POLL_SECONDS, NEUTRAL_SLATE_HEX, NOX_ELEVATED, NOX_HIGH, NOX_MODERATE,
    SSE_CONNECT_TIMEOUT_SECS, SSE_IDLE_TIMEOUT_SECS, TVOC_ELEVATED, TVOC_HIGH, TVOC_MODERATE,
    USER_AGENT,
};
use crate::tray::format_tooltip_text;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WidgetPayload {
    /// Collector status (`online`, `degraded`, `offline`). Missing on older
    /// gateways, which are assumed to be reachable if they answered at all.
    pub status: Option<String>,
    /// Age of the last successful monitor poll when this payload was built.
    /// `None` for older gateways and `-1` when the monitor never checked in.
    pub last_seen_seconds_ago: Option<i64>,
    pub timestamp: Option<i64>,
    pub aqi: f64,
    pub aqi_desc: String,
    pub aqi_color: String,
    pub co2: f64,
    pub temp: String,
    pub temp_c: String,
    pub humidity: String,
    pub updated: String,
    /// VOC/NOx and the CO2 category are newer gateway fields. Older gateways
    /// omit them, so they simply take no part in "worst of" selection.
    #[serde(default)]
    pub co2_category: Option<String>,
    #[serde(default)]
    pub tvoc_index: Option<f64>,
    #[serde(default)]
    pub nox_index: Option<f64>,
    #[serde(default)]
    pub pm25: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DeviceInfo {
    pub serialno: String,
    pub firmware: String,
    pub model: String,
    pub wifi_rssi: i32,
    pub boot_count: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RawTelemetry {
    pub pm01: f64,
    pub pm02: f64,
    pub pm10: f64,
    pub pm02_comp: f64,
    pub rco2: f64,
    pub atmp: f64,
    pub atmp_comp: f64,
    pub rhum: f64,
    pub rhum_comp: f64,
    pub tvoc_index: f64,
    pub tvoc_raw: f64,
    pub nox_index: f64,
    pub nox_raw: f64,
    pub boot_count: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ProcessedTelemetry {
    pub aqi_pm25: f64,
    pub aqi_category: String,
    pub aqi_color: String,
    pub nowcast_aqi: f64,
    pub co2_level: String,
    pub co2_category: String,
    pub temp_f: f64,
    pub temp_c: f64,
    pub humidity: f64,
    pub dew_point_c: f64,
    pub dew_point_f: f64,
    pub heat_index_c: f64,
    pub heat_index_f: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LivePayload {
    pub status: String,
    pub is_simulated: bool,
    pub error_message: Option<String>,
    pub last_seen_seconds_ago: i64,
    pub timestamp: i64,
    pub latency_ms: u64,
    pub device: DeviceInfo,
    pub raw: RawTelemetry,
    pub processed: ProcessedTelemetry,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HistoryPoint {
    pub timestamp: i64,
    pub pm01: f64,
    pub pm02_comp: f64,
    pub pm10: f64,
    pub rco2: f64,
    pub atmp_comp: f64,
    pub rhum_comp: f64,
    pub tvoc_index: f64,
    pub nox_index: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelemetrySnapshot {
    pub connection_state: String,
    pub live: Option<LivePayload>,
    pub widget: Option<WidgetPayload>,
    pub history: Vec<HistoryPoint>,
    pub last_error: Option<String>,
    pub last_updated_at_ms: i64,
    /// `last_seen_seconds_ago` as reported by the newest accepted payload, and
    /// when it was accepted. Kept at snapshot level so switching between idle
    /// widget polls and the flyout's SSE stream does not reset the age clock.
    pub last_seen_base_seconds: i64,
    pub last_seen_at_ms: i64,
}

impl Default for TelemetrySnapshot {
    fn default() -> Self {
        Self {
            connection_state: "unconfigured".to_string(),
            live: None,
            widget: None,
            history: Vec::new(),
            last_error: None,
            last_updated_at_ms: 0,
            last_seen_base_seconds: -1,
            last_seen_at_ms: 0,
        }
    }
}

impl TelemetrySnapshot {
    /// Seconds since the device was last heard from, aged forward by the time
    /// elapsed since the payload that reported it.
    ///
    /// The payload's `last_seen_seconds_ago` is frozen at the moment the
    /// gateway produced it, so an offline gateway would otherwise report the
    /// same "last seen" value forever and look fresher than it is.
    pub fn effective_last_seen_seconds(&self) -> Option<i64> {
        if self.last_seen_base_seconds < 0 {
            return None;
        }
        let since_ms = (Utc::now().timestamp_millis() - self.last_seen_at_ms).max(0);
        Some(self.last_seen_base_seconds + since_ms / 1000)
    }

    pub fn has_valid_telemetry(&self) -> bool {
        if self.connection_state == "unconfigured" || self.connection_state == "offline" {
            return false;
        }
        if let Some(live) = &self.live
            && live.timestamp > 0
        {
            return true;
        }
        if let Some(widget) = &self.widget
            && widget.updated != "--"
            && widget.aqi_desc != "No Data"
        {
            return true;
        }
        false
    }

    pub fn select_badge_color(&self) -> String {
        if !self.has_valid_telemetry() {
            return NEUTRAL_SLATE_HEX.to_string();
        }
        if let Some(live) = &self.live
            && live.timestamp > 0
            && !live.processed.aqi_color.trim().is_empty()
        {
            return live.processed.aqi_color.clone();
        }
        if let Some(widget) = &self.widget
            && !widget.aqi_color.trim().is_empty()
        {
            return widget.aqi_color.clone();
        }
        NEUTRAL_SLATE_HEX.to_string()
    }

    pub fn tray_visual_inputs(&self, settings: &AppSettings) -> (String, Option<String>, String) {
        let (badge, aqi_label) = self
            .select_metric_visual(settings)
            .unwrap_or_else(|| (NEUTRAL_SLATE_HEX.to_string(), None));
        let tooltip = if let Some(live) = &self.live {
            if live.timestamp > 0 {
                format_tooltip_text(
                    &self.connection_state,
                    Some(live.processed.aqi_pm25),
                    Some(&live.processed.aqi_category),
                    Some(live.raw.rco2),
                    Some(live.processed.temp_f),
                    Some(live.processed.temp_c),
                    Some(live.processed.humidity),
                    self.effective_last_seen_seconds(),
                    settings,
                )
            } else {
                format_tooltip_text(
                    &self.connection_state,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    self.effective_last_seen_seconds(),
                    settings,
                )
            }
        } else if let Some(widget) = &self.widget {
            if widget.updated != "--" && widget.aqi_desc != "No Data" {
                let tf = widget.temp.trim_end_matches("°F").parse::<f64>().ok();
                let tc = widget.temp_c.trim_end_matches("°C").parse::<f64>().ok();
                let rh = widget.humidity.trim_end_matches('%').parse::<f64>().ok();
                format_tooltip_text(
                    &self.connection_state,
                    Some(widget.aqi),
                    Some(&widget.aqi_desc),
                    Some(widget.co2),
                    tf,
                    tc,
                    rh,
                    self.effective_last_seen_seconds(),
                    settings,
                )
            } else {
                format_tooltip_text(
                    &self.connection_state,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    self.effective_last_seen_seconds(),
                    settings,
                )
            }
        } else {
            format_tooltip_text(
                &self.connection_state,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                settings,
            )
        };

        let tooltip = match self.voc_tooltip_suffix() {
            Some(suffix) => crate::tray::clamp_tooltip(&format!("{tooltip}{suffix}")),
            None => tooltip,
        };

        (badge, aqi_label, tooltip)
    }
}

const HEX_GREEN: &str = "#10B981";
const HEX_AMBER: &str = "#F59E0B";
const HEX_ORANGE: &str = "#F97316";
const HEX_RED: &str = "#F43F5E";
const HEX_SKY: &str = "#38BDF8";

/// Relative severity of one air-quality lane. Comfort lanes (temperature,
/// humidity) reuse the same ranks so the ring badge can still carry a color.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Severity {
    Good,
    Moderate,
    Elevated,
    High,
}

struct MetricCandidate {
    severity: Severity,
    hex: String,
    label: String,
    /// Tie-break order inside "worst": AQI first, then VOC/NOx, then CO2.
    rank: u8,
}

/// Everything a badge metric can be derived from, normalized across the live
/// and widget payloads.
struct TrayReading {
    aqi: Option<f64>,
    aqi_hex: Option<String>,
    pm25: Option<f64>,
    co2: Option<f64>,
    co2_category: Option<String>,
    tvoc: Option<f64>,
    nox: Option<f64>,
    temp_c: Option<f64>,
    temp_f: Option<f64>,
    humidity: Option<f64>,
}

fn finite_positive(v: f64) -> Option<f64> {
    (v.is_finite() && v > 0.0).then_some(v)
}

fn metric_label(v: f64) -> String {
    format!("{:.0}", v.clamp(0.0, 999.0))
}

/// EPA PM2.5 bands, matching the gateway's AQI breakpoints.
fn pm25_severity(pm: f64) -> Severity {
    if pm <= 12.0 {
        Severity::Good
    } else if pm <= 35.4 {
        Severity::Moderate
    } else if pm <= 55.4 {
        Severity::Elevated
    } else {
        Severity::High
    }
}

fn aqi_severity(aqi: f64) -> Severity {
    if aqi <= 50.0 {
        Severity::Good
    } else if aqi <= 100.0 {
        Severity::Moderate
    } else if aqi <= 150.0 {
        Severity::Elevated
    } else {
        Severity::High
    }
}

fn aqi_hex_for(severity: Severity) -> &'static str {
    match severity {
        Severity::Good => HEX_GREEN,
        Severity::Moderate => HEX_AMBER,
        Severity::Elevated => HEX_ORANGE,
        Severity::High => HEX_RED,
    }
}

fn co2_severity(ppm: f64, category: Option<&str>) -> Severity {
    match category {
        Some("optimal") => return Severity::Good,
        Some("fair") => return Severity::Moderate,
        Some("poor") => return Severity::Elevated,
        Some("critical") => return Severity::High,
        _ => {}
    }
    if ppm < 800.0 {
        Severity::Good
    } else if ppm < 1000.0 {
        Severity::Moderate
    } else if ppm < 1400.0 {
        Severity::Elevated
    } else {
        Severity::High
    }
}

fn co2_hex_for(severity: Severity) -> &'static str {
    match severity {
        Severity::Good => HEX_GREEN,
        Severity::Moderate => HEX_AMBER,
        Severity::Elevated => HEX_ORANGE,
        Severity::High => HEX_RED,
    }
}

/// Thresholds mirror the VOCs tile: 150/250/400 for TVOC, 5/20/100 for NOx.
fn voc_severity(tvoc: f64, nox: f64) -> Severity {
    if tvoc >= TVOC_HIGH || nox >= NOX_HIGH {
        Severity::High
    } else if tvoc >= TVOC_ELEVATED || nox >= NOX_ELEVATED {
        Severity::Elevated
    } else if tvoc >= TVOC_MODERATE || nox >= NOX_MODERATE {
        Severity::Moderate
    } else {
        Severity::Good
    }
}

fn nox_severity(nox: f64) -> Severity {
    if nox >= NOX_HIGH {
        Severity::High
    } else if nox >= NOX_ELEVATED {
        Severity::Elevated
    } else if nox >= NOX_MODERATE {
        Severity::Moderate
    } else {
        Severity::Good
    }
}

/// The VOCs tile paints moderate as sky, then amber/red. Keep that palette.
fn voc_hex_for(severity: Severity) -> &'static str {
    match severity {
        Severity::Good => HEX_GREEN,
        Severity::Moderate => HEX_SKY,
        Severity::Elevated => HEX_AMBER,
        Severity::High => HEX_RED,
    }
}

/// Comfort bands for the informational lanes. They never enter "worst" — a
/// dry room should not repaint the badge red as if the air were polluted.
fn temp_severity(temp_c: f64) -> Severity {
    if !(10.0..=30.0).contains(&temp_c) {
        Severity::High
    } else if !(18.0..=26.0).contains(&temp_c) {
        Severity::Moderate
    } else {
        Severity::Good
    }
}

fn humidity_severity(rh: f64) -> Severity {
    if !(20.0..=70.0).contains(&rh) {
        Severity::High
    } else if !(30.0..=60.0).contains(&rh) {
        Severity::Moderate
    } else {
        Severity::Good
    }
}

impl TrayReading {
    fn aqi_candidate(&self) -> Option<MetricCandidate> {
        let aqi = self.aqi?;
        if !aqi.is_finite() {
            return None;
        }
        let severity = aqi_severity(aqi);
        Some(MetricCandidate {
            severity,
            hex: self
                .aqi_hex
                .clone()
                .filter(|c| !c.trim().is_empty())
                .unwrap_or_else(|| aqi_hex_for(severity).to_string()),
            label: metric_label(aqi),
            rank: 0,
        })
    }

    fn pm25_candidate(&self) -> Option<MetricCandidate> {
        let pm = self.pm25.filter(|v| v.is_finite())?;
        let severity = pm25_severity(pm);
        Some(MetricCandidate {
            severity,
            hex: aqi_hex_for(severity).to_string(),
            label: metric_label(pm),
            rank: 3,
        })
    }

    fn co2_candidate(&self) -> Option<MetricCandidate> {
        let co2 = self.co2.filter(|v| v.is_finite() && *v > 0.0)?;
        let severity = co2_severity(co2, self.co2_category.as_deref());
        Some(MetricCandidate {
            severity,
            hex: co2_hex_for(severity).to_string(),
            label: metric_label(co2),
            rank: 2,
        })
    }

    fn voc_candidate(&self) -> Option<MetricCandidate> {
        let tvoc = self.tvoc.filter(|v| v.is_finite() && *v > 0.0)?;
        let nox = self.nox.unwrap_or(0.0);
        let severity = voc_severity(tvoc, nox);
        Some(MetricCandidate {
            severity,
            hex: voc_hex_for(severity).to_string(),
            label: metric_label(tvoc),
            rank: 1,
        })
    }

    fn nox_candidate(&self) -> Option<MetricCandidate> {
        let nox = self.nox.filter(|v| v.is_finite() && *v >= 0.0)?;
        let severity = nox_severity(nox);
        Some(MetricCandidate {
            severity,
            hex: voc_hex_for(severity).to_string(),
            label: metric_label(nox),
            rank: 4,
        })
    }

    fn temp_candidate(&self, unit: &str) -> Option<MetricCandidate> {
        let temp_c = self.temp_c.filter(|v| v.is_finite())?;
        let display = if unit == "c" {
            self.temp_c?
        } else {
            self.temp_f?
        };
        let severity = temp_severity(temp_c);
        Some(MetricCandidate {
            severity,
            hex: aqi_hex_for(severity).to_string(),
            label: metric_label(display.abs()),
            rank: 5,
        })
    }

    fn humidity_candidate(&self) -> Option<MetricCandidate> {
        let rh = self.humidity.filter(|v| v.is_finite())?;
        let severity = humidity_severity(rh);
        Some(MetricCandidate {
            severity,
            hex: aqi_hex_for(severity).to_string(),
            label: metric_label(rh),
            rank: 6,
        })
    }

    /// Worst air-quality lane. AQI already encodes PM2.5, so PM2.5 is only
    /// selectable explicitly; comfort lanes stay out of this comparison.
    fn worst_candidate(&self) -> Option<MetricCandidate> {
        let mut best = self.aqi_candidate();
        for candidate in [self.voc_candidate(), self.co2_candidate()]
            .into_iter()
            .flatten()
        {
            match &best {
                None => best = Some(candidate),
                Some(current)
                    if candidate.severity > current.severity
                        || (candidate.severity == current.severity
                            && candidate.rank < current.rank) =>
                {
                    best = Some(candidate);
                }
                Some(_) => {}
            }
        }
        best
    }

    fn candidate_for(&self, metric: &str, temp_unit: &str) -> Option<MetricCandidate> {
        match metric {
            "aqi" => self.aqi_candidate(),
            "pm25" => self.pm25_candidate(),
            "co2" => self.co2_candidate(),
            "voc" => self.voc_candidate(),
            "nox" => self.nox_candidate(),
            "temp" => self.temp_candidate(temp_unit),
            "humidity" => self.humidity_candidate(),
            _ => self.worst_candidate(),
        }
    }
}

impl TelemetrySnapshot {
    fn tray_reading(&self) -> Option<TrayReading> {
        if !self.has_valid_telemetry() {
            return None;
        }
        if let Some(live) = &self.live
            && live.timestamp > 0
        {
            return Some(TrayReading {
                aqi: Some(live.processed.aqi_pm25),
                aqi_hex: Some(live.processed.aqi_color.clone()),
                pm25: live.raw.pm02_comp.is_finite().then_some(live.raw.pm02_comp),
                co2: Some(live.raw.rco2),
                co2_category: Some(live.processed.co2_category.clone()),
                tvoc: finite_positive(live.raw.tvoc_index),
                nox: Some(live.raw.nox_index),
                temp_c: Some(live.processed.temp_c),
                temp_f: Some(live.processed.temp_f),
                humidity: Some(live.processed.humidity),
            });
        }
        if let Some(widget) = &self.widget
            && widget.updated != "--"
            && widget.aqi_desc != "No Data"
        {
            return Some(TrayReading {
                aqi: Some(widget.aqi),
                aqi_hex: Some(widget.aqi_color.clone()),
                pm25: widget.pm25.filter(|v| v.is_finite()),
                co2: Some(widget.co2),
                co2_category: widget.co2_category.clone(),
                tvoc: widget.tvoc_index.filter(|v| v.is_finite() && *v > 0.0),
                nox: widget.nox_index,
                temp_c: widget
                    .temp_c
                    .trim_end_matches('C')
                    .trim_end_matches('°')
                    .trim()
                    .parse::<f64>()
                    .ok(),
                temp_f: widget
                    .temp
                    .trim_end_matches('F')
                    .trim_end_matches('°')
                    .trim()
                    .parse::<f64>()
                    .ok(),
                humidity: widget
                    .humidity
                    .trim_end_matches('%')
                    .trim()
                    .parse::<f64>()
                    .ok(),
            });
        }
        None
    }

    /// Badge color and digits for the metric selected in settings. `None`
    /// means there is no trustworthy reading to show.
    fn select_metric_visual(&self, settings: &AppSettings) -> Option<(String, Option<String>)> {
        let reading = self.tray_reading()?;
        let candidate =
            reading.candidate_for(settings.tray_metric.as_str(), &settings.temp_unit)?;
        Some((candidate.hex, Some(candidate.label)))
    }

    /// VOC/NOx are appended to the tooltip regardless of the badge metric.
    fn voc_tooltip_suffix(&self) -> Option<String> {
        if let Some(live) = &self.live
            && live.timestamp > 0
            && live.raw.tvoc_index.is_finite()
            && live.raw.tvoc_index > 0.0
        {
            return Some(format!(
                " · VOC {:.0} · NOx {:.0}",
                live.raw.tvoc_index, live.raw.nox_index
            ));
        }
        let widget = self.widget.as_ref()?;
        if widget.updated == "--" || widget.aqi_desc == "No Data" {
            return None;
        }
        let tvoc = widget.tvoc_index.filter(|v| v.is_finite() && *v > 0.0)?;
        Some(format!(
            " · VOC {tvoc:.0} · NOx {:.0}",
            widget.nox_index.unwrap_or(0.0)
        ))
    }
}

pub struct SharedAppState {
    pub settings: RwLock<AppSettings>,
    pub snapshot: RwLock<TelemetrySnapshot>,
    pub flyout_visible: AtomicBool,
    pub wake_notify: Arc<Notify>,
    pub force_reconnect: AtomicBool,
    pub http: reqwest::Client,
    pub sse_http: reqwest::Client,
    pub last_history_fetch_ms: AtomicI64,
}

impl SharedAppState {
    pub fn new() -> Arc<Self> {
        let initial_settings = load_settings();
        let mut initial_snapshot = TelemetrySnapshot::default();
        if !initial_settings.gateway_url.trim().is_empty() {
            initial_snapshot.connection_state = "connecting".to_string();
        }
        Arc::new(Self {
            settings: RwLock::new(initial_settings),
            snapshot: RwLock::new(initial_snapshot),
            flyout_visible: AtomicBool::new(false),
            wake_notify: Arc::new(Notify::new()),
            force_reconnect: AtomicBool::new(false),
            http: reqwest::Client::builder()
                .user_agent(USER_AGENT)
                .timeout(Duration::from_secs(HTTP_TIMEOUT_SECS))
                .build()
                .expect("HTTP client build"),
            sse_http: reqwest::Client::builder()
                .user_agent(USER_AGENT)
                .connect_timeout(Duration::from_secs(SSE_CONNECT_TIMEOUT_SECS))
                .build()
                .expect("SSE HTTP client build"),
            last_history_fetch_ms: AtomicI64::new(0),
        })
    }

    pub fn read_settings(&self) -> AppSettings {
        // Recover from poisoning instead of silently falling back to defaults:
        // a poisoned lock means a thread panicked while writing, not that the
        // stored settings are invalid.
        self.settings
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn read_snapshot(&self) -> TelemetrySnapshot {
        self.snapshot
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn write_settings(&self) -> std::sync::RwLockWriteGuard<'_, AppSettings> {
        self.settings
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn write_snapshot(&self) -> std::sync::RwLockWriteGuard<'_, TelemetrySnapshot> {
        self.snapshot
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn set_flyout_visible(&self, visible: bool) {
        self.flyout_visible.store(visible, Ordering::SeqCst);
        self.wake_notify.notify_waiters();
    }

    pub fn trigger_refresh(&self) {
        self.wake_notify.notify_waiters();
    }

    /// Wake the poller and force an open SSE stream to reconnect. Used after a
    /// system resume, when the existing socket may be half-open.
    pub fn request_stream_reconnect(&self) {
        self.force_reconnect.store(true, Ordering::SeqCst);
        self.wake_notify.notify_waiters();
    }
}

async fn fetch_history_if_stale(state: &SharedAppState, base_url: &str) {
    let now_ms = Utc::now().timestamp_millis();
    let prev_ms = state.last_history_fetch_ms.load(Ordering::Relaxed);
    let has_history = state
        .snapshot
        .read()
        .map(|s| !s.history.is_empty())
        .unwrap_or(false);

    if has_history && now_ms - prev_ms < HISTORY_STALE_MS {
        return;
    }

    let now = Utc::now().timestamp();
    let start = now - HISTORY_WINDOW_SECS;
    let history_url = format!(
        "{base_url}/api/v1/history?start={start}&end={now}&interval={HISTORY_INTERVAL_SECS}"
    );
    if let Ok(resp) = state.http.get(&history_url).send().await
        && resp.status().is_success()
        && let Ok(points) = resp.json::<Vec<HistoryPoint>>().await
    {
        {
            let mut snap = state.write_snapshot();
            snap.history = points;
        }
        state.last_history_fetch_ms.store(now_ms, Ordering::Relaxed);
    }
}

/// Advances the reconnect backoff one step: initial -> medium -> max.
fn next_backoff(current: u64) -> u64 {
    if current == BACKOFF_INITIAL_SECS {
        BACKOFF_MED_SECS
    } else {
        BACKOFF_MAX_SECS
    }
}

pub fn spawn_poller(
    rt_handle: &tokio::runtime::Handle,
    state: Arc<SharedAppState>,
    ctx: egui::Context,
) {
    rt_handle.spawn(async move {
        let mut backoff_secs = BACKOFF_INITIAL_SECS;

        loop {
            let settings = state.read_settings();
            let base_url = settings.gateway_url.trim().trim_end_matches('/').to_string();

            if base_url.is_empty() {
                {
            let mut snap = state.write_snapshot();
                    snap.connection_state = "unconfigured".to_string();
                    snap.live = None;
                    snap.widget = None;
                    snap.history.clear();
                    snap.last_error = None;
                }
                ctx.request_repaint();
                state.wake_notify.notified().await;
                continue;
            }

            if state.flyout_visible.load(Ordering::SeqCst) {
                fetch_history_if_stale(&state, &base_url).await;
                ctx.request_repaint();

                let stream_url = format!("{base_url}/api/v1/stream");
                match state.sse_http.get(&stream_url).send().await {
                    Ok(resp) if resp.status().is_success() => {
                        backoff_secs = BACKOFF_INITIAL_SECS;
                        state.force_reconnect.store(false, Ordering::SeqCst);
                        let mut stream = resp.bytes_stream();
                        let mut buffer = String::new();
                        let mut dropped_stream = false;

                        while state.flyout_visible.load(Ordering::SeqCst) {
                            tokio::select! {
                                _ = state.wake_notify.notified() => {
                                    if !state.flyout_visible.load(Ordering::SeqCst) {
                                        break;
                                    }
                                    if state.force_reconnect.swap(false, Ordering::SeqCst) {
                                        break;
                                    }
                                    // Refresh URL / history if user just edited settings
                                    let latest_url = state.read_settings().gateway_url.trim().trim_end_matches('/').to_string();
                                    if latest_url != base_url {
                                        break;
                                    }
                                }
                                chunk = tokio::time::timeout(
                                    Duration::from_secs(SSE_IDLE_TIMEOUT_SECS),
                                    stream.next(),
                                ) => {
                                    match chunk {
                                        Err(_) => {
                                            dropped_stream = true;
                                            break;
                                        }
                                        Ok(Some(Ok(bytes))) => {
                                            buffer.push_str(&String::from_utf8_lossy(&bytes));
                                            while let Some(pos) = buffer.find("\n\n") {
                                                let event_block = buffer[..pos].to_string();
                                                buffer.drain(..pos + 2);
                                                for line in event_block.lines() {
                                                    if let Some(json_str) = line.strip_prefix("data:")
                                                        && let Ok(live) = serde_json::from_str::<LivePayload>(json_str.trim()) {
                                                            let now_ms = Utc::now().timestamp_millis();
                                                            {
            let mut snap = state.write_snapshot();
                                                                snap.connection_state = live.status.clone();
                                                                snap.last_error = live.error_message.clone();
                                                                snap.last_updated_at_ms = now_ms;
                                                                snap.last_seen_base_seconds = live.last_seen_seconds_ago;
                                                                snap.last_seen_at_ms = now_ms;
                                                                snap.live = Some(live);
                                                            }
                                                            ctx.request_repaint();
                                                        }
                                                }
                                            }
                                        }
                                        Ok(_) => {
                                            dropped_stream = true;
                                            break;
                                        },
                                    }
                                }
                            }
                        }

                        // The stream ended or was cut while the flyout is still
                        // open. Without a delay here a gateway that accepts the
                        // connection then drops it would spin this loop, and
                        // leaving the state as "online" would present the last
                        // frame as live until the reconnect succeeds.
                        if dropped_stream && state.flyout_visible.load(Ordering::SeqCst) {
                            {
            let mut snap = state.write_snapshot();
                                snap.connection_state = "offline".to_string();
                                snap.last_error = Some("Gateway stream disconnected".to_string());
                            }
                            ctx.request_repaint();

                            let sleep_dur = Duration::from_secs(backoff_secs);
                            backoff_secs = next_backoff(backoff_secs);
                            tokio::select! {
                                _ = tokio::time::sleep(sleep_dur) => {}
                                _ = state.wake_notify.notified() => {}
                            }
                        }
                    }
                    Err(e) => {
                        {
            let mut snap = state.write_snapshot();
                            snap.connection_state = "offline".to_string();
                            snap.last_error = Some(format!("Gateway unreachable: {e}"));
                        }
                        ctx.request_repaint();

                        let sleep_dur = Duration::from_secs(backoff_secs);
                        backoff_secs = next_backoff(backoff_secs);
                        tokio::select! {
                            _ = tokio::time::sleep(sleep_dur) => {}
                            _ = state.wake_notify.notified() => {}
                        }
                    }
                    Ok(resp) => {
                        {
            let mut snap = state.write_snapshot();
                            snap.connection_state = "offline".to_string();
                            snap.last_error = Some(format!("Gateway HTTP {}", resp.status()));
                        }
                        ctx.request_repaint();

                        let sleep_dur = Duration::from_secs(backoff_secs);
                        backoff_secs = next_backoff(backoff_secs);
                        tokio::select! {
                            _ = tokio::time::sleep(sleep_dur) => {}
                            _ = state.wake_notify.notified() => {}
                        }
                    }
                }
            } else {
                // Idle tray mode: single tiny /api/v1/widget poll
                let widget_url = format!("{base_url}/api/v1/widget");
                match state.http.get(&widget_url).send().await {
                    Ok(resp) if resp.status().is_success() => {
                        if let Ok(widget) = resp.json::<WidgetPayload>().await {
                            backoff_secs = BACKOFF_INITIAL_SECS;
                            let connection_state = widget
                                .status
                                .as_deref()
                                .filter(|state| !state.is_empty())
                                .unwrap_or("online")
                                .to_string();
                            let last_seen_base = widget.last_seen_seconds_ago.unwrap_or(-1);
                            let now_ms = Utc::now().timestamp_millis();
                            {
            let mut snap = state.write_snapshot();
                                snap.connection_state = connection_state;
                                snap.last_seen_base_seconds = last_seen_base;
                                snap.last_seen_at_ms = now_ms;
                                snap.last_updated_at_ms = now_ms;
                                // Idle polling must not keep serving the last
                                // flyout's SSE payload once the stream is gone.
                                snap.live = None;
                                snap.widget = Some(widget);
                                snap.last_error = None;
                            }
                        }
                    }
                    Ok(resp) => {
                        {
            let mut snap = state.write_snapshot();
                            snap.connection_state = "offline".to_string();
                            snap.last_error = Some(format!("Gateway HTTP {}", resp.status()));
                        }
                    }
                    Err(e) => {
                        {
            let mut snap = state.write_snapshot();
                            snap.connection_state = "offline".to_string();
                            snap.last_error = Some(format!("Gateway unreachable: {e}"));
                        }
                    }
                }

                // Trigger App::logic() once to refresh tray icon/tooltip if changed
                ctx.request_repaint();

                let poll_secs = settings
                    .idle_poll_seconds
                    .clamp(MIN_IDLE_POLL_SECONDS, MAX_IDLE_POLL_SECONDS);
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(poll_secs)) => {}
                    _ = state.wake_notify.notified() => {}
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_last_seen_forward_while_offline() {
        let now_ms = Utc::now().timestamp_millis();
        let snap = TelemetrySnapshot {
            connection_state: "offline".to_string(),
            last_updated_at_ms: now_ms - 30_000,
            last_seen_base_seconds: 5,
            last_seen_at_ms: now_ms - 30_000,
            live: Some(LivePayload {
                timestamp: 1700000000,
                last_seen_seconds_ago: 5,
                ..Default::default()
            }),
            ..Default::default()
        };
        let seen = snap
            .effective_last_seen_seconds()
            .expect("valid last_seen should report a value");
        // 5s reported at payload time plus the 30s since it arrived.
        assert!((34..=36).contains(&seen), "unexpected last_seen {seen}");
    }

    #[test]
    fn ages_last_seen_from_idle_widget_payload() {
        let now_ms = Utc::now().timestamp_millis();
        let snap = TelemetrySnapshot {
            connection_state: "offline".to_string(),
            last_seen_base_seconds: 90,
            last_seen_at_ms: now_ms - 20_000,
            widget: Some(WidgetPayload {
                status: Some("offline".to_string()),
                last_seen_seconds_ago: Some(90),
                ..Default::default()
            }),
            ..Default::default()
        };
        let seen = snap
            .effective_last_seen_seconds()
            .expect("widget last_seen should age");
        assert!((108..=112).contains(&seen), "unexpected last_seen {seen}");
        assert!(!snap.has_valid_telemetry());
    }

    #[test]
    fn widget_status_is_optional_for_older_gateways() {
        let widget: WidgetPayload = serde_json::from_str(r#"{"aqi":12,"updated":"--"}"#)
            .expect("legacy widget payload parses");
        assert_eq!(widget.status, None);
        assert_eq!(widget.last_seen_seconds_ago, None);
        assert_eq!(widget.timestamp, None);
    }

    #[test]
    fn reports_no_last_seen_when_device_never_checked_in() {
        let snap = TelemetrySnapshot {
            last_seen_at_ms: Utc::now().timestamp_millis(),
            live: Some(LivePayload {
                last_seen_seconds_ago: -1,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(snap.effective_last_seen_seconds(), None);
    }

    #[test]
    fn backoff_steps_through_each_stage_and_caps() {
        assert_eq!(next_backoff(BACKOFF_INITIAL_SECS), BACKOFF_MED_SECS);
        assert_eq!(next_backoff(BACKOFF_MED_SECS), BACKOFF_MAX_SECS);
        assert_eq!(next_backoff(BACKOFF_MAX_SECS), BACKOFF_MAX_SECS);
    }

    #[test]
    fn handles_partial_gateway_payload_without_crashing() {
        let json = r##"{
            "status": "online",
            "timestamp": 1700000000,
            "device": { "model": "ONE_INDOOR" },
            "raw": { "rco2": 620 },
            "processed": { "aqi_pm25": 18, "aqi_color": "#10B981" }
        }"##;
        let live: LivePayload = serde_json::from_str(json).expect("partial payload parses");
        assert_eq!(live.device.model, "ONE_INDOOR");
        assert_eq!(live.device.firmware, "");
        assert_eq!(live.raw.pm02_comp, 0.0);
        assert_eq!(live.processed.aqi_pm25, 18.0);
    }

    #[test]
    fn enforces_neutral_slate_when_timestamp_zero_or_offline() {
        let mut snap = TelemetrySnapshot {
            connection_state: "online".to_string(),
            live: Some(LivePayload {
                timestamp: 0,
                processed: ProcessedTelemetry {
                    aqi_color: "#10B981".to_string(),
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(!snap.has_valid_telemetry());
        assert_eq!(snap.select_badge_color(), NEUTRAL_SLATE_HEX);

        snap.live.as_mut().unwrap().timestamp = 1700000000;
        assert!(snap.has_valid_telemetry());
        assert_eq!(snap.select_badge_color(), "#10B981");

        snap.connection_state = "offline".to_string();
        assert!(!snap.has_valid_telemetry());
        assert_eq!(snap.select_badge_color(), NEUTRAL_SLATE_HEX);
    }

    fn live_snapshot() -> TelemetrySnapshot {
        TelemetrySnapshot {
            connection_state: "online".to_string(),
            live: Some(LivePayload {
                status: "online".to_string(),
                timestamp: 1700000000,
                raw: RawTelemetry {
                    rco2: 690.0,
                    pm02_comp: 4.0,
                    tvoc_index: 409.0,
                    nox_index: 1.0,
                    ..Default::default()
                },
                processed: ProcessedTelemetry {
                    aqi_pm25: 17.0,
                    aqi_category: "Good".to_string(),
                    aqi_color: "#10B981".to_string(),
                    co2_category: "optimal".to_string(),
                    temp_c: 24.7,
                    temp_f: 76.5,
                    humidity: 36.2,
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn settings_for(metric: &str) -> AppSettings {
        AppSettings {
            gateway_url: "http://gateway".to_string(),
            tray_metric: metric.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn worst_metric_surfaces_voc_over_a_green_aqi() {
        let snap = live_snapshot();
        let (badge, label, tooltip) = snap.tray_visual_inputs(&settings_for("worst"));
        assert_eq!(badge, HEX_RED);
        assert_eq!(label.as_deref(), Some("409"));
        assert!(tooltip.contains("VOC 409"), "tooltip: {tooltip}");
    }

    #[test]
    fn explicit_metrics_pick_their_own_value() {
        let snap = live_snapshot();
        for (metric, expected) in [
            ("aqi", "17"),
            ("pm25", "4"),
            ("co2", "690"),
            ("voc", "409"),
            ("nox", "1"),
            ("temp", "76"),
            ("humidity", "36"),
        ] {
            let (_, label, _) = snap.tray_visual_inputs(&settings_for(metric));
            assert_eq!(label.as_deref(), Some(expected), "metric {metric}");
        }
    }

    #[test]
    fn worst_falls_back_to_aqi_when_widget_lacks_voc() {
        // Older gateways omit the VOC fields; "worst" must still render.
        let snapshot = TelemetrySnapshot {
            connection_state: "online".to_string(),
            widget: Some(WidgetPayload {
                aqi: 12.0,
                aqi_desc: "Good".to_string(),
                aqi_color: "#10B981".to_string(),
                co2: 600.0,
                temp: "76°F".to_string(),
                temp_c: "25°C".to_string(),
                humidity: "36%".to_string(),
                updated: "12:00 PM".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (badge, label, tooltip) = snapshot.tray_visual_inputs(&settings_for("worst"));
        assert_eq!(badge, HEX_GREEN);
        assert_eq!(label.as_deref(), Some("12"));
        assert!(!tooltip.contains("VOC"));
    }

    #[test]
    fn worst_ignores_comfort_lanes() {
        let mut snap = live_snapshot();
        if let Some(live) = snap.live.as_mut() {
            live.raw.tvoc_index = 80.0;
            live.raw.nox_index = 1.0;
            live.processed.humidity = 15.0;
            live.processed.temp_c = 8.0;
            live.processed.temp_f = 46.4;
        }
        let (badge, label, _) = snap.tray_visual_inputs(&settings_for("worst"));
        assert_eq!(badge, HEX_GREEN);
        assert_eq!(label.as_deref(), Some("17"));
    }
}
