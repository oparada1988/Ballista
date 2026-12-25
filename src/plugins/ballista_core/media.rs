use crate::core::plugin_bridge::BridgeConfigRow;
use crate::native_sdk::plugin::{
    make_row, ActionContext, BallistaAction, ConfigChange, ConfigContext, HostCommand, LabelPos,
    SlotSurface,
};
use crate::plugins::ballista_core::system_metrics::{draw_cairo_text, parse_hex};
use crate::plugins::ballista_core::volume::backend::{
    AudioTargetStatus, PipeWireAudioService, TargetKind, DEFAULT_SINK_TOKEN, DEFAULT_SOURCE_TOKEN,
};
use crate::plugins::ballista_core::volume::{build_app_options, build_device_options};
use gio::prelude::*;
use glib::VariantTy;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MEDIA_MODES: &[&str] = &[
    "Play / Pause",
    "Play",
    "Pause",
    "Next Track",
    "Previous Track",
    "Stop",
    "Track Info",
];

const DIAL_ROTATE_MODES: &[&str] = &["Prev / Next Track", "Volume +/-", "Seek ±5s"];
const DIAL_CARD_LAYOUTS: &[&str] = &["Full Art Backdrop", "Split Cover"];
const STITCH_VOL_SOURCES: &[&str] = &[
    "Auto (MPRIS → PipeWire Fallback)",
    "MPRIS Player",
    "PipeWire Volume Source",
];
const STITCH_STEP_OPTIONS: &[&str] = &["1%", "2%", "5%", "10%"];
const STITCH_STEP_VALUES: &[i32] = &[1, 2, 5, 10];
const STITCH_MAX_VOL_OPTIONS: &[&str] = &["100% (Standard)", "150% (Over-Amplify)"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialVolumeSource {
    Auto,
    Mpris,
    PipeWire,
}

impl DialVolumeSource {
    pub fn from_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "mpris" => Self::Mpris,
            "pipewire" | "pw" | "system" => Self::PipeWire,
            _ => Self::Auto,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Mpris => "mpris",
            Self::PipeWire => "pipewire",
        }
    }

    pub fn index(self) -> usize {
        match self {
            Self::Auto => 0,
            Self::Mpris => 1,
            Self::PipeWire => 2,
        }
    }

    pub fn from_index(i: usize) -> Self {
        match i {
            1 => Self::Mpris,
            2 => Self::PipeWire,
            _ => Self::Auto,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct CachedArt {
    pub width: i32,
    pub height: i32,
    pub bgra_premul: Vec<u8>,
    pub blur_width: i32,
    pub blur_height: i32,
    pub blurred_bgra_premul: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct MprisPlayerInfo {
    pub bus_name: String,
    pub identity: String,
    pub status: String, // "Playing", "Paused", "Stopped"
    pub title: String,
    pub artist: String,
    pub album: String,
    pub art_url: String,
    pub volume: f64,
    pub has_volume: bool,
    pub length_us: i64,
    pub position_us: i64,
    pub rate: f64,
    pub polled_at: Instant,
}

impl Default for MprisPlayerInfo {
    fn default() -> Self {
        Self {
            bus_name: String::new(),
            identity: String::new(),
            status: "Stopped".to_string(),
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            art_url: String::new(),
            volume: 1.0,
            has_volume: false,
            length_us: 0,
            position_us: 0,
            rate: 1.0,
            polled_at: Instant::now(),
        }
    }
}

impl MprisPlayerInfo {
    /// Returns smoothly interpolated current playback position in microseconds.
    pub fn estimated_position_us(&self) -> i64 {
        let mut pos = self.position_us.max(0);
        if self.status == "Playing" {
            let elapsed_us = self.polled_at.elapsed().as_micros() as f64;
            let rate = if self.rate > 0.0 { self.rate } else { 1.0 };
            pos += (elapsed_us * rate) as i64;
        }
        if self.length_us > 0 {
            pos.clamp(0, self.length_us.max(0))
        } else {
            pos.max(0)
        }
    }
}

#[derive(Default)]
struct MprisSnapshot {
    players: Vec<MprisPlayerInfo>,
    art_cache: HashMap<String, Arc<CachedArt>>,
    art_failed_at: HashMap<String, Instant>,
    art_in_flight: HashMap<String, bool>,
    last_requested: Option<Instant>,
    poll_requested: bool,
}

fn players_semantic_sig(players: &[MprisPlayerInfo]) -> String {
    let mut out = String::new();
    for p in players {
        out.push_str(&p.bus_name);
        out.push('|');
        out.push_str(&p.identity);
        out.push('|');
        out.push_str(&p.status);
        out.push('|');
        out.push_str(&p.title);
        out.push('|');
        out.push_str(&p.artist);
        out.push('|');
        out.push_str(&p.album);
        out.push('|');
        out.push_str(&p.art_url);
        out.push('|');
        out.push_str(&format!("{:.2}:{}", p.volume, p.length_us / 1_000_000));
        out.push(';');
    }
    out
}

/// Shared native Linux D-Bus MPRIS2 monitor (zero playerctl subprocesses, event-driven D-Bus
/// `PropertiesChanged` / `Seeked` / `NameOwnerChanged` signals + lightweight 900 ms fallback).
/// Uses lazy Condvar idle gating so D-Bus polling pauses completely when zero Media tiles are active.
pub struct MprisService {
    state: Arc<Mutex<MprisSnapshot>>,
    cv: Arc<Condvar>,
    version: Arc<AtomicU64>,
    last_update_ms: Arc<AtomicU64>,
}

static MPRIS_SINGLETON: OnceLock<Arc<MprisService>> = OnceLock::new();

impl MprisService {
    pub fn global() -> Arc<Self> {
        MPRIS_SINGLETON
            .get_or_init(|| {
                let state = Arc::new(Mutex::new(MprisSnapshot::default()));
                let cv = Arc::new(Condvar::new());
                let version = Arc::new(AtomicU64::new(1));
                let last_update_ms = Arc::new(AtomicU64::new(0));
                let svc = Arc::new(Self {
                    state: state.clone(),
                    cv: cv.clone(),
                    version: version.clone(),
                    last_update_ms: last_update_ms.clone(),
                });

                // 1. Dedicated event-driven D-Bus signal listener thread (instant < 10 ms track/status updates)
                {
                    let state_sig = state.clone();
                    let cv_sig = cv.clone();
                    let last_upd_sig = last_update_ms.clone();
                    let _ = std::thread::Builder::new()
                        .name("mpris-dbus-signals".into())
                        .spawn(move || {
                            let ctx = glib::MainContext::new();
                            let _ = ctx.with_thread_default(|| {
                                let Ok(conn) =
                                    gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE)
                                else {
                                    return;
                                };
                                let trigger_wake = |st: &Arc<Mutex<MprisSnapshot>>,
                                                    cv: &Arc<Condvar>,
                                                    upd: &Arc<AtomicU64>| {
                                    let mut guard = st.lock().unwrap();
                                    let active = guard
                                        .last_requested
                                        .map(|t| t.elapsed() < Duration::from_secs(6))
                                        .unwrap_or(false);
                                    if active {
                                        guard.poll_requested = true;
                                        upd.store(now_epoch_ms(), Ordering::Relaxed);
                                        cv.notify_all();
                                    }
                                };

                                let st1 = state_sig.clone();
                                let cv1 = cv_sig.clone();
                                let up1 = last_upd_sig.clone();
                                let _sub_props = conn.subscribe_to_signal(
                                    None,
                                    Some("org.freedesktop.DBus.Properties"),
                                    Some("PropertiesChanged"),
                                    Some("/org/mpris/MediaPlayer2"),
                                    None,
                                    gio::DBusSignalFlags::NONE,
                                    move |_| {
                                        trigger_wake(&st1, &cv1, &up1);
                                    },
                                );

                                let st2 = state_sig.clone();
                                let cv2 = cv_sig.clone();
                                let up2 = last_upd_sig.clone();
                                let _sub_seek = conn.subscribe_to_signal(
                                    None,
                                    Some("org.mpris.MediaPlayer2.Player"),
                                    Some("Seeked"),
                                    Some("/org/mpris/MediaPlayer2"),
                                    None,
                                    gio::DBusSignalFlags::NONE,
                                    move |_| {
                                        trigger_wake(&st2, &cv2, &up2);
                                    },
                                );

                                let st3 = state_sig.clone();
                                let cv3 = cv_sig.clone();
                                let up3 = last_upd_sig.clone();
                                let _sub_owner = conn.subscribe_to_signal(
                                    Some("org.freedesktop.DBus"),
                                    Some("org.freedesktop.DBus"),
                                    Some("NameOwnerChanged"),
                                    Some("/org/freedesktop/DBus"),
                                    None,
                                    gio::DBusSignalFlags::NONE,
                                    move |sig| {
                                        let is_mpris = sig
                                            .parameters
                                            .child_value(0)
                                            .str()
                                            .map(|n| n.starts_with("org.mpris.MediaPlayer2."))
                                            .unwrap_or(false);
                                        if is_mpris {
                                            trigger_wake(&st3, &cv3, &up3);
                                        }
                                    },
                                );

                                let ml = glib::MainLoop::new(Some(&ctx), false);
                                ml.run();
                            });
                        });
                }

                // 2. Event-woken MPRIS poller + album-art fetch/blur worker
                let state_bg = state.clone();
                let cv_bg = cv.clone();
                let ver_bg = version.clone();
                let upd_bg = last_update_ms.clone();
                std::thread::spawn(move || {
                    let mut cached_bus: Option<gio::DBusConnection> = None;
                    let mut last_sig = String::new();
                    loop {
                        // Sleep cleanly until a Media action or inspector requests MPRIS state (6s active window)
                        {
                            let mut guard = state_bg.lock().unwrap();
                            loop {
                                let active = guard
                                    .last_requested
                                    .map(|t| t.elapsed() < Duration::from_secs(6))
                                    .unwrap_or(false);
                                if active {
                                    guard.poll_requested = false;
                                    break;
                                }
                                guard = cv_bg.wait(guard).unwrap();
                            }
                        }

                        if cached_bus.as_ref().map(|c| c.is_closed()).unwrap_or(true) {
                            cached_bus =
                                gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE).ok();
                        }
                        let players = cached_bus
                            .as_ref()
                            .map(poll_mpris_players)
                            .unwrap_or_default();
                        let cur_sig = players_semantic_sig(&players);

                        let urls_to_fetch: Vec<String> = {
                            let mut guard = state_bg.lock().unwrap();
                            let mut fetch = Vec::new();
                            for p in &players {
                                if p.art_url.is_empty()
                                    || guard.art_cache.contains_key(&p.art_url)
                                    || guard.art_in_flight.contains_key(&p.art_url)
                                {
                                    continue;
                                }
                                // Retry transient CDN/network failures after a short 5s cooldown
                                if let Some(failed_at) = guard.art_failed_at.get(&p.art_url) {
                                    if failed_at.elapsed() < Duration::from_secs(5) {
                                        continue;
                                    }
                                }
                                guard.art_in_flight.insert(p.art_url.clone(), true);
                                fetch.push(p.art_url.clone());
                            }
                            guard.players = players;
                            fetch
                        };

                        if cur_sig != last_sig {
                            last_sig = cur_sig;
                            ver_bg.fetch_add(1, Ordering::AcqRel);
                            upd_bg.store(now_epoch_ms(), Ordering::Relaxed);
                        }

                        for url in urls_to_fetch {
                            let st_art = state_bg.clone();
                            let ver_art = ver_bg.clone();
                            let upd_art = upd_bg.clone();
                            std::thread::spawn(move || {
                                let decoded = fetch_and_decode_art(&url).map(Arc::new);
                                let mut guard = st_art.lock().unwrap();
                                guard.art_in_flight.remove(&url);
                                if let Some(art) = decoded {
                                    guard.art_failed_at.remove(&url);
                                    if guard.art_cache.len() > 16 {
                                        guard.art_cache.clear();
                                    }
                                    guard.art_cache.insert(url, art);
                                    ver_art.fetch_add(1, Ordering::AcqRel);
                                    upd_art.store(now_epoch_ms(), Ordering::Relaxed);
                                } else {
                                    if guard.art_failed_at.len() > 32 {
                                        guard.art_failed_at.clear();
                                    }
                                    guard.art_failed_at.insert(url, Instant::now());
                                }
                            });
                        }

                        // Wait up to 900 ms OR wake immediately on D-Bus signal / transport command!
                        {
                            let mut guard = state_bg.lock().unwrap();
                            if !guard.poll_requested {
                                let (g, _) = cv_bg
                                    .wait_timeout(guard, Duration::from_millis(900))
                                    .unwrap();
                                guard = g;
                            }
                            drop(guard);
                        }
                    }
                });
                svc
            })
            .clone()
    }

    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }

    pub fn recently_updated(&self, window: Duration) -> bool {
        let last = self.last_update_ms.load(Ordering::Relaxed);
        if last == 0 {
            return false;
        }
        now_epoch_ms().saturating_sub(last) < window.as_millis() as u64
    }

    pub fn request_immediate_poll(&self) {
        let mut guard = self.state.lock().unwrap();
        guard.last_requested = Some(Instant::now());
        guard.poll_requested = true;
        self.last_update_ms.store(now_epoch_ms(), Ordering::Relaxed);
        self.cv.notify_all();
    }

    fn touch_activity(&self, guard: &mut MprisSnapshot) {
        let was_idle = guard
            .last_requested
            .map(|t| t.elapsed() >= Duration::from_secs(6))
            .unwrap_or(true);
        guard.last_requested = Some(Instant::now());
        if was_idle {
            guard.poll_requested = true;
            self.last_update_ms.store(now_epoch_ms(), Ordering::Relaxed);
            self.cv.notify_all();
        }
    }

    pub fn list_identities(&self) -> Vec<String> {
        let mut guard = self.state.lock().unwrap();
        self.touch_activity(&mut guard);
        let mut out = vec!["Auto (Active Player)".to_string()];
        for p in &guard.players {
            let label = if !p.identity.is_empty() {
                p.identity.clone()
            } else {
                p.bus_name
                    .trim_start_matches("org.mpris.MediaPlayer2.")
                    .to_string()
            };
            if !out.contains(&label) {
                out.push(label);
            }
        }
        out
    }

    pub fn resolve_player(
        &self,
        preferred: &str,
    ) -> Option<(MprisPlayerInfo, Option<Arc<CachedArt>>)> {
        let mut guard = self.state.lock().unwrap();
        self.touch_activity(&mut guard);
        if guard.players.is_empty() {
            return None;
        }
        let chosen = if !preferred.is_empty() && preferred != "Auto (Active Player)" {
            guard
                .players
                .iter()
                .find(|p| {
                    p.identity.eq_ignore_ascii_case(preferred) || p.bus_name.contains(preferred)
                })
                .cloned()
        } else {
            guard
                .players
                .iter()
                .find(|p| p.status == "Playing")
                .or_else(|| {
                    guard
                        .players
                        .iter()
                        .find(|p| p.status == "Paused" && !p.title.is_empty())
                })
                .or_else(|| guard.players.first())
                .cloned()
        }?;

        let art = guard.art_cache.get(&chosen.art_url).cloned();
        Some((chosen, art))
    }

    pub fn invoke_transport(&self, preferred: &str, method: &str) {
        let target_bus = self.resolve_player(preferred).map(|(p, _)| p.bus_name);
        let Some(bus) = target_bus else {
            return;
        };
        let method_owned = method.to_string();
        std::thread::spawn(move || {
            call_mpris_method(&bus, &method_owned);
            let svc = MprisService::global();
            svc.request_immediate_poll();
            std::thread::sleep(Duration::from_millis(180));
            svc.request_immediate_poll();
        });
    }

    pub fn adjust_volume(&self, preferred: &str, delta: i32) {
        let target = self
            .resolve_player(preferred)
            .map(|(p, _)| (p.bus_name, p.volume));
        let Some((bus, cur_vol)) = target else {
            return;
        };
        let new_vol = (cur_vol + (delta as f64) * 0.05).clamp(0.0, 1.0);
        self.set_volume_bus(&bus, new_vol);
    }

    pub fn set_volume_pct(&self, preferred: &str, pct: i32) -> bool {
        let target = self.resolve_player(preferred).map(|(p, _)| p.bus_name);
        let Some(bus) = target else {
            return false;
        };
        let new_vol = (pct.clamp(0, 100) as f64) / 100.0;
        self.set_volume_bus(&bus, new_vol);
        true
    }

    fn set_volume_bus(&self, bus: &str, new_vol: f64) {
        {
            let mut guard = self.state.lock().unwrap();
            for p in &mut guard.players {
                if p.bus_name == bus {
                    p.volume = new_vol;
                }
            }
        }
        let bus_owned = bus.to_string();
        std::thread::spawn(move || {
            set_mpris_volume(&bus_owned, new_vol);
        });
    }

    pub fn seek_offset(&self, preferred: &str, offset_us: i64) {
        let target_bus = self.resolve_player(preferred).map(|(p, _)| p.bus_name);
        let Some(bus) = target_bus else {
            return;
        };
        std::thread::spawn(move || {
            call_mpris_seek(&bus, offset_us);
        });
    }
}

pub fn trigger_mpris_action(action_name: &str) {
    let method = match action_name.to_lowercase().as_str() {
        "play" => "Play",
        "pause" => "Pause",
        "next" | "next track" => "Next",
        "previous" | "prev" | "previous track" => "Previous",
        "stop" => "Stop",
        _ => "PlayPause",
    };
    MprisService::global().invoke_transport("Auto (Active Player)", method);
}

static NEXT_MEDIA_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
struct GridTileEntry {
    instance_id: u64,
    player_pref: String,
    show_art: bool,
    accent_color: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StitchedTileInfo {
    pub master_key: usize,
    pub tile_col: usize,
    pub tile_row: usize,
    pub span_cols: usize,
    pub span_rows: usize,
    pub is_master: bool,
    pub master_player_pref: String,
    pub master_show_art: bool,
    pub master_accent_color: String,
}

#[derive(Default)]
struct DeviceGridState {
    grid_rows: usize,
    grid_cols: usize,
    tiles: HashMap<usize, GridTileEntry>,
    computed: HashMap<usize, StitchedTileInfo>,
    version: u64,
}

impl DeviceGridState {
    fn recompute(&mut self) {
        let mut next: HashMap<usize, StitchedTileInfo> = HashMap::new();
        if self.grid_rows >= 2 && self.grid_cols >= 2 && self.tiles.len() >= 4 {
            let mut claimed: HashSet<usize> = HashSet::new();
            // Greedy largest-square detection (3x3 before 2x2), scanning top-left to bottom-right
            for n in [3usize, 2usize] {
                if n > self.grid_rows || n > self.grid_cols {
                    continue;
                }
                for r in 0..=(self.grid_rows - n) {
                    for c in 0..=(self.grid_cols - n) {
                        let mut all_free = true;
                        'check: for dr in 0..n {
                            for dc in 0..n {
                                let idx = (r + dr) * self.grid_cols + (c + dc);
                                if !self.tiles.contains_key(&idx) || claimed.contains(&idx) {
                                    all_free = false;
                                    break 'check;
                                }
                            }
                        }
                        if all_free {
                            let master_key = r * self.grid_cols + c;
                            let master_entry = self.tiles[&master_key].clone();
                            for dr in 0..n {
                                for dc in 0..n {
                                    let idx = (r + dr) * self.grid_cols + (c + dc);
                                    claimed.insert(idx);
                                    next.insert(
                                        idx,
                                        StitchedTileInfo {
                                            master_key,
                                            tile_col: dc,
                                            tile_row: dr,
                                            span_cols: n,
                                            span_rows: n,
                                            is_master: idx == master_key,
                                            master_player_pref: master_entry.player_pref.clone(),
                                            master_show_art: master_entry.show_art,
                                            master_accent_color: master_entry.accent_color.clone(),
                                        },
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        if self.computed != next {
            self.computed = next;
            self.version = self.version.wrapping_add(1);
        }
    }
}

/// Process-wide per-device registry of active `Track Info` Media keys that opt into auto-stitching.
/// Detects adjacent 2x2 and 3x3 key squares automatically and lets the top-left master key
/// govern player selection, album art visibility, and accent color for all stitched tiles.
struct TrackInfoGridRegistry {
    devices: Mutex<HashMap<String, DeviceGridState>>,
}

static TRACK_INFO_GRID_REGISTRY: OnceLock<TrackInfoGridRegistry> = OnceLock::new();

fn grid_registry() -> &'static TrackInfoGridRegistry {
    TRACK_INFO_GRID_REGISTRY.get_or_init(|| TrackInfoGridRegistry {
        devices: Mutex::new(HashMap::new()),
    })
}

impl TrackInfoGridRegistry {
    fn upsert(
        &self,
        device_key: &str,
        key_idx: usize,
        grid_rows: usize,
        grid_cols: usize,
        entry: GridTileEntry,
    ) {
        if device_key.is_empty() {
            return;
        }
        let mut guard = self.devices.lock().unwrap();
        let dev = guard.entry(device_key.to_string()).or_default();
        let dims_changed = dev.grid_rows != grid_rows || dev.grid_cols != grid_cols;
        let entry_changed = dev.tiles.get(&key_idx) != Some(&entry);
        if dims_changed || entry_changed {
            dev.grid_rows = grid_rows;
            dev.grid_cols = grid_cols;
            dev.tiles.insert(key_idx, entry);
            dev.recompute();
            // Always bump version when an active tile changes so master-setting edits propagate in <=250ms
            dev.version = dev.version.wrapping_add(1);
        }
    }

    fn remove(&self, device_key: &str, key_idx: usize, instance_id: u64) {
        if device_key.is_empty() {
            return;
        }
        let mut guard = self.devices.lock().unwrap();
        let Some(dev) = guard.get_mut(device_key) else {
            return;
        };
        if dev.tiles.get(&key_idx).map(|e| e.instance_id) == Some(instance_id) {
            dev.tiles.remove(&key_idx);
            dev.recompute();
            dev.version = dev.version.wrapping_add(1);
            if dev.tiles.is_empty() {
                guard.remove(device_key);
            }
        }
    }

    fn lookup(&self, device_key: &str, key_idx: usize) -> (Option<StitchedTileInfo>, u64) {
        if device_key.is_empty() {
            return (None, 0);
        }
        let guard = self.devices.lock().unwrap();
        match guard.get(device_key) {
            Some(dev) => (dev.computed.get(&key_idx).cloned(), dev.version),
            None => (None, 0),
        }
    }

    fn version(&self, device_key: &str) -> u64 {
        if device_key.is_empty() {
            return 0;
        }
        let guard = self.devices.lock().unwrap();
        guard.get(device_key).map(|d| d.version).unwrap_or(0)
    }
}

fn parse_key_slot_idx(slot: &str) -> Option<usize> {
    slot.strip_prefix("key_")?.parse::<usize>().ok()
}

fn parse_dial_slot_idx(slot: &str) -> Option<usize> {
    slot.strip_prefix("dial_")?.parse::<usize>().ok()
}

/// Returns the `(left_dial, right_dial)` zero-based indices of the two middle dials
/// (Dials 2 & 3 = `(1, 2)` on 4-dial Stream Deck +, or Dials 3 & 4 = `(2, 3)` on 6-dial + XL).
fn middle_dial_indices(grid_cols: usize) -> (usize, usize) {
    if grid_cols >= 9 {
        (2, 3)
    } else {
        (1, 2)
    }
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StitchedDialMasterConfig {
    pub player_pref: String,
    pub album_backdrop: bool,
    pub show_progress: bool,
    pub accent_color: String,
    pub bg_opacity: u8,
    pub volume_source: DialVolumeSource,
    pub pw_target_kind: TargetKind,
    pub pw_target_id: String,
    pub pw_app_name: String,
    pub vol_step_pct: i32,
    pub vol_max_pct: i32,
}

impl Default for StitchedDialMasterConfig {
    fn default() -> Self {
        Self {
            player_pref: "Auto (Active Player)".to_string(),
            album_backdrop: false,
            show_progress: true,
            accent_color: "#9146ff".to_string(),
            bg_opacity: 100,
            volume_source: DialVolumeSource::Auto,
            pw_target_kind: TargetKind::Sink,
            pw_target_id: DEFAULT_SINK_TOKEN.to_string(),
            pw_app_name: "Spotify".to_string(),
            vol_step_pct: 5,
            vol_max_pct: 100,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StitchedDialInfo {
    pub master_dial: usize,
    pub partner_dial: usize,
    pub is_left: bool,
    pub master_config: StitchedDialMasterConfig,
}

#[derive(Debug, Clone)]
struct DialStitchEntry {
    instance_id: u64,
    config: StitchedDialMasterConfig,
}

#[derive(Debug, Clone)]
struct StitchedDialRuntime {
    flash_control: FlashControl,
    flash_until: Option<Instant>,
    volume_hud_until: Option<Instant>,
    mpris_muted: bool,
    mpris_pre_mute_pct: i32,
    mpris_optimistic_pct: Option<(i32, Instant)>,
}

impl Default for StitchedDialRuntime {
    fn default() -> Self {
        Self {
            flash_control: FlashControl::None,
            flash_until: None,
            volume_hud_until: None,
            mpris_muted: false,
            mpris_pre_mute_pct: 50,
            mpris_optimistic_pct: None,
        }
    }
}

#[derive(Default)]
struct DeviceDialStitchState {
    left_dial: usize,
    right_dial: usize,
    dials: HashMap<usize, DialStitchEntry>,
    computed: HashMap<usize, StitchedDialInfo>,
    runtime: StitchedDialRuntime,
    version: u64,
}

impl DeviceDialStitchState {
    fn recompute(&mut self) {
        let mut next: HashMap<usize, StitchedDialInfo> = HashMap::new();
        if self.left_dial < self.right_dial
            && self.dials.contains_key(&self.left_dial)
            && self.dials.contains_key(&self.right_dial)
        {
            let master_cfg = self.dials[&self.left_dial].config.clone();
            next.insert(
                self.left_dial,
                StitchedDialInfo {
                    master_dial: self.left_dial,
                    partner_dial: self.right_dial,
                    is_left: true,
                    master_config: master_cfg.clone(),
                },
            );
            next.insert(
                self.right_dial,
                StitchedDialInfo {
                    master_dial: self.left_dial,
                    partner_dial: self.right_dial,
                    is_left: false,
                    master_config: master_cfg,
                },
            );
        }
        if self.computed != next {
            self.computed = next;
            self.version = self.version.wrapping_add(1);
        }
    }
}

/// Process-wide per-device registry that auto-stitches Media placed on the two middle dials
/// (e.g. Dial 2 & Dial 3 on Stream Deck +) into a seamless 400×100 wide Media Player card.
struct MiddleDialStitchRegistry {
    devices: Mutex<HashMap<String, DeviceDialStitchState>>,
    last_activity_ms: AtomicU64,
}

static DIAL_STITCH_REGISTRY: OnceLock<MiddleDialStitchRegistry> = OnceLock::new();

fn dial_stitch_registry() -> &'static MiddleDialStitchRegistry {
    DIAL_STITCH_REGISTRY.get_or_init(|| MiddleDialStitchRegistry {
        devices: Mutex::new(HashMap::new()),
        last_activity_ms: AtomicU64::new(0),
    })
}

impl MiddleDialStitchRegistry {
    fn touch(&self) {
        self.last_activity_ms
            .store(now_epoch_ms(), Ordering::Relaxed);
    }

    fn recently_active(&self, window: Duration) -> bool {
        let last = self.last_activity_ms.load(Ordering::Relaxed);
        if last == 0 {
            return false;
        }
        now_epoch_ms().saturating_sub(last) < window.as_millis() as u64
    }

    fn upsert(
        &self,
        device_key: &str,
        dial_idx: usize,
        left_dial: usize,
        right_dial: usize,
        entry: DialStitchEntry,
    ) {
        if device_key.is_empty() {
            return;
        }
        let mut guard = self.devices.lock().unwrap();
        let dev = guard.entry(device_key.to_string()).or_default();
        let changed = dev.left_dial != left_dial
            || dev.right_dial != right_dial
            || dev
                .dials
                .get(&dial_idx)
                .map(|prev| prev.instance_id != entry.instance_id || prev.config != entry.config)
                .unwrap_or(true);
        if changed {
            dev.left_dial = left_dial;
            dev.right_dial = right_dial;
            dev.dials.insert(dial_idx, entry);
            dev.recompute();
            dev.version = dev.version.wrapping_add(1);
            self.touch();
        }
    }

    fn remove(&self, device_key: &str, dial_idx: usize, instance_id: u64) {
        if device_key.is_empty() {
            return;
        }
        let mut guard = self.devices.lock().unwrap();
        let Some(dev) = guard.get_mut(device_key) else {
            return;
        };
        if dev.dials.get(&dial_idx).map(|e| e.instance_id) == Some(instance_id) {
            dev.dials.remove(&dial_idx);
            dev.recompute();
            dev.version = dev.version.wrapping_add(1);
            self.touch();
            if dev.dials.is_empty() {
                guard.remove(device_key);
            }
        }
    }

    fn lookup(&self, device_key: &str, dial_idx: usize) -> (Option<StitchedDialInfo>, u64) {
        if device_key.is_empty() {
            return (None, 0);
        }
        let guard = self.devices.lock().unwrap();
        match guard.get(device_key) {
            Some(dev) => (dev.computed.get(&dial_idx).cloned(), dev.version),
            None => (None, 0),
        }
    }

    fn version(&self, device_key: &str) -> u64 {
        if device_key.is_empty() {
            return 0;
        }
        let guard = self.devices.lock().unwrap();
        guard.get(device_key).map(|d| d.version).unwrap_or(0)
    }

    fn set_flash(&self, device_key: &str, ctrl: FlashControl) {
        if device_key.is_empty() {
            return;
        }
        let mut guard = self.devices.lock().unwrap();
        if let Some(dev) = guard.get_mut(device_key) {
            dev.runtime.flash_control = ctrl;
            dev.runtime.flash_until = Some(Instant::now() + Duration::from_millis(420));
            dev.version = dev.version.wrapping_add(1);
            self.touch();
        }
    }

    fn runtime_snapshot(&self, device_key: &str) -> StitchedDialRuntime {
        if device_key.is_empty() {
            return StitchedDialRuntime::default();
        }
        let guard = self.devices.lock().unwrap();
        guard
            .get(device_key)
            .map(|d| d.runtime.clone())
            .unwrap_or_default()
    }

    fn arm_volume_hud(&self, device_key: &str) {
        if device_key.is_empty() {
            return;
        }
        let mut guard = self.devices.lock().unwrap();
        if let Some(dev) = guard.get_mut(device_key) {
            dev.runtime.volume_hud_until = Some(Instant::now() + Duration::from_secs(3));
            dev.version = dev.version.wrapping_add(1);
            self.touch();
        }
    }

    fn is_volume_hud_active(&self, device_key: &str) -> bool {
        if device_key.is_empty() {
            return false;
        }
        let guard = self.devices.lock().unwrap();
        guard
            .get(device_key)
            .and_then(|d| d.runtime.volume_hud_until)
            .map(|until| Instant::now() < until)
            .unwrap_or(false)
    }

    fn update_mpris_vol_state(&self, device_key: &str, pct: i32, muted: bool, pre_mute: Option<i32>) {
        if device_key.is_empty() {
            return;
        }
        let mut guard = self.devices.lock().unwrap();
        if let Some(dev) = guard.get_mut(device_key) {
            dev.runtime.mpris_muted = muted;
            if let Some(pm) = pre_mute {
                dev.runtime.mpris_pre_mute_pct = pm.clamp(5, 100);
            }
            dev.runtime.mpris_optimistic_pct = Some((pct.clamp(0, 100), Instant::now()));
            dev.version = dev.version.wrapping_add(1);
            self.touch();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlashControl {
    None,
    Prev,
    PlayPause,
    Next,
    Mute,
}

pub struct MediaAction {
    instance_id: u64,
    surface: SlotSurface,
    device_key: String,
    slot_key: Option<usize>,
    slot_dial: Option<usize>,
    registered_device: String,
    registered_key: Option<usize>,
    registered_dial_device: String,
    registered_dial: Option<usize>,
    mode_idx: usize,
    dial_rotate_mode: usize, // 0 = Prev/Next Track, 1 = Volume, 2 = Seek ±5s
    dial_layout: usize,      // 0 = Full Art Backdrop, 1 = Split Cover
    show_progress: bool,
    player_pref: String,
    show_art_backdrop: bool,
    show_track_info: bool,
    auto_grid: bool,
    auto_dial_stitch: bool,
    stitch_album_backdrop: bool, // disabled by default
    stitch_bg_opacity: u8,       // 0..=100 (default 100)
    stitch_volume_source: DialVolumeSource,
    stitch_pw_target_kind: TargetKind,
    stitch_pw_target_id: String,
    stitch_pw_app_name: String,
    stitch_vol_step_pct: i32,
    stitch_vol_max_pct: i32,
    accent_color: String,
    stitched_tile: Option<StitchedTileInfo>,
    stitched_dial: Option<StitchedDialInfo>,
    seen_layout_ver: u64,
    seen_dial_ver: u64,
    last_mpris_ver: u64,
    was_vol_hud_active: bool,
    pw_service: Arc<PipeWireAudioService>,
    pw_acquired: bool,
    last_pw_ver: u64,
    cached_pw_status: AudioTargetStatus,
    cached_player: Option<MprisPlayerInfo>,
    cached_art: Option<Arc<CachedArt>>,
    last_sig: String,
    last_track_skip: Option<Instant>,
    flash_control: FlashControl,
    flash_until: Option<Instant>,
    labels_cleared: bool,
}

impl Drop for MediaAction {
    fn drop(&mut self) {
        if let Some(k) = self.registered_key.take() {
            grid_registry().remove(&self.registered_device, k, self.instance_id);
        }
        if let Some(d) = self.registered_dial.take() {
            dial_stitch_registry().remove(&self.registered_dial_device, d, self.instance_id);
        }
        if self.pw_acquired {
            self.pw_service.release();
            self.pw_acquired = false;
        }
    }
}

impl MediaAction {
    pub fn new() -> Self {
        Self {
            instance_id: NEXT_MEDIA_INSTANCE_ID.fetch_add(1, Ordering::Relaxed),
            surface: SlotSurface::Key,
            device_key: String::new(),
            slot_key: None,
            slot_dial: None,
            registered_device: String::new(),
            registered_key: None,
            registered_dial_device: String::new(),
            registered_dial: None,
            mode_idx: 0,
            dial_rotate_mode: 0,
            dial_layout: 0,
            show_progress: true,
            player_pref: "Auto (Active Player)".to_string(),
            show_art_backdrop: true,
            show_track_info: true,
            auto_grid: true,
            auto_dial_stitch: true,
            stitch_album_backdrop: false,
            stitch_bg_opacity: 100,
            stitch_volume_source: DialVolumeSource::Auto,
            stitch_pw_target_kind: TargetKind::Sink,
            stitch_pw_target_id: DEFAULT_SINK_TOKEN.to_string(),
            stitch_pw_app_name: "Spotify".to_string(),
            stitch_vol_step_pct: 5,
            stitch_vol_max_pct: 100,
            accent_color: "#9146ff".to_string(),
            stitched_tile: None,
            stitched_dial: None,
            seen_layout_ver: 0,
            seen_dial_ver: 0,
            last_mpris_ver: 0,
            was_vol_hud_active: false,
            pw_service: PipeWireAudioService::global(),
            pw_acquired: false,
            last_pw_ver: 0,
            cached_pw_status: AudioTargetStatus::default(),
            cached_player: None,
            cached_art: None,
            last_sig: String::new(),
            last_track_skip: None,
            flash_control: FlashControl::None,
            flash_until: None,
            labels_cleared: false,
        }
    }

    fn effective_player_pref(&self) -> &str {
        if let Some(ref st) = self.stitched_dial {
            &st.master_config.player_pref
        } else if let Some(ref st) = self.stitched_tile {
            &st.master_player_pref
        } else {
            &self.player_pref
        }
    }

    fn effective_show_art(&self) -> bool {
        if let Some(ref st) = self.stitched_tile {
            st.master_show_art
        } else {
            self.show_art_backdrop
        }
    }

    fn effective_accent_color(&self) -> &str {
        if let Some(ref st) = self.stitched_dial {
            &st.master_config.accent_color
        } else if let Some(ref st) = self.stitched_tile {
            &st.master_accent_color
        } else {
            &self.accent_color
        }
    }

    fn own_dial_master_config(&self) -> StitchedDialMasterConfig {
        StitchedDialMasterConfig {
            player_pref: self.player_pref.clone(),
            album_backdrop: self.stitch_album_backdrop,
            show_progress: self.show_progress,
            accent_color: self.accent_color.clone(),
            bg_opacity: self.stitch_bg_opacity,
            volume_source: self.stitch_volume_source,
            pw_target_kind: self.stitch_pw_target_kind,
            pw_target_id: self.stitch_pw_target_id.clone(),
            pw_app_name: self.stitch_pw_app_name.clone(),
            vol_step_pct: self.stitch_vol_step_pct,
            vol_max_pct: self.stitch_vol_max_pct,
        }
    }

    fn sync_pw_lease(&mut self) {
        let need_pw = self
            .stitched_dial
            .as_ref()
            .map(|st| st.master_config.volume_source != DialVolumeSource::Mpris)
            .unwrap_or(false);
        if need_pw && !self.pw_acquired {
            self.pw_service.acquire();
            self.pw_acquired = true;
        } else if !need_pw && self.pw_acquired {
            self.pw_service.release();
            self.pw_acquired = false;
        }
    }

    fn effective_pw_target(&self) -> (TargetKind, String) {
        if let Some(ref st) = self.stitched_dial {
            let cfg = &st.master_config;
            let tid = if cfg.pw_target_kind == TargetKind::App {
                cfg.pw_app_name.clone()
            } else {
                cfg.pw_target_id.clone()
            };
            (cfg.pw_target_kind, tid)
        } else {
            let tid = if self.stitch_pw_target_kind == TargetKind::App {
                self.stitch_pw_app_name.clone()
            } else {
                self.stitch_pw_target_id.clone()
            };
            (self.stitch_pw_target_kind, tid)
        }
    }

    /// Resolves the live `(vol_pct, max_pct, muted, caption, using_mpris)` for the right-side
    /// Volume Panel on a stitched 2-dial Media card.
    fn resolve_stitched_volume(&self) -> (i32, i32, bool, String, bool) {
        let Some(ref st) = self.stitched_dial else {
            return (100, 100, false, "VOL · PRESS MUTE".to_string(), true);
        };
        let cfg = &st.master_config;
        let rt = dial_stitch_registry().runtime_snapshot(&self.device_key);

        let mpris_ready = self
            .cached_player
            .as_ref()
            .map(|p| p.has_volume && p.status != "Stopped")
            .unwrap_or(false);
        let use_mpris = match cfg.volume_source {
            DialVolumeSource::Mpris => true,
            DialVolumeSource::PipeWire => false,
            DialVolumeSource::Auto => mpris_ready,
        };

        if use_mpris {
            let optimistic = rt
                .mpris_optimistic_pct
                .filter(|(_, t)| t.elapsed() < Duration::from_millis(2200))
                .map(|(v, _)| v);
            let raw_pct = optimistic.unwrap_or_else(|| {
                self.cached_player
                    .as_ref()
                    .map(|p| (p.volume * 100.0).round().clamp(0.0, 100.0) as i32)
                    .unwrap_or(100)
            });
            let muted = rt.mpris_muted || raw_pct == 0;
            let caption = if muted {
                "MUTED · PRESS".to_string()
            } else {
                "PLAYER VOL · MUTE".to_string()
            };
            (raw_pct, 100, muted, caption, true)
        } else {
            let vol = self.cached_pw_status.volume_pct.clamp(0, cfg.vol_max_pct);
            let muted = self.cached_pw_status.muted;
            let caption = if muted {
                "MUTED · PRESS".to_string()
            } else if !self.cached_pw_status.display_name.is_empty() {
                self.cached_pw_status.display_name.clone()
            } else {
                "VOL · PRESS MUTE".to_string()
            };
            (vol, cfg.vol_max_pct, muted, caption, false)
        }
    }

    fn adjust_stitched_volume(&mut self, delta_steps: i32, ctx: &mut ActionContext) {
        let Some(ref st) = self.stitched_dial.clone() else {
            return;
        };
        let cfg = &st.master_config;
        let (cur_vol, max_pct, _muted, _, using_mpris) = self.resolve_stitched_volume();
        let delta_pct = delta_steps * cfg.vol_step_pct;

        if using_mpris {
            let next_pct = (cur_vol + delta_pct).clamp(0, 100);
            let muted = next_pct == 0;
            let pre_mute = if next_pct > 0 { Some(next_pct) } else { None };
            MprisService::global().set_volume_pct(&cfg.player_pref, next_pct);
            dial_stitch_registry().update_mpris_vol_state(&self.device_key, next_pct, muted, pre_mute);
            if let Some(ref mut p) = self.cached_player {
                p.volume = (next_pct as f64) / 100.0;
            }
        } else {
            let (kind, tid) = self.effective_pw_target();
            if !self.pw_service.is_target_excluded(kind, &tid) {
                let current = self.pw_service.resolve_target(kind, &tid).volume_pct.max(0);
                let next = (current + delta_pct).clamp(0, max_pct);
                self.cached_pw_status.volume_pct = next;
                self.pw_service.set_volume(kind, &tid, next, max_pct);
                self.last_pw_ver = self.pw_service.version();
                dial_stitch_registry().touch();
            }
        }
        dial_stitch_registry().arm_volume_hud(&self.device_key);
        self.last_sig.clear();
        ctx.mark_dirty();
    }

    fn toggle_stitched_mute(&mut self, ctx: &mut ActionContext) {
        let Some(ref st) = self.stitched_dial.clone() else {
            return;
        };
        let cfg = &st.master_config;
        let (cur_vol, _max_pct, muted, _, using_mpris) = self.resolve_stitched_volume();

        if using_mpris {
            let rt = dial_stitch_registry().runtime_snapshot(&self.device_key);
            if muted {
                let restore = rt.mpris_pre_mute_pct.clamp(5, 100);
                MprisService::global().set_volume_pct(&cfg.player_pref, restore);
                dial_stitch_registry().update_mpris_vol_state(&self.device_key, restore, false, None);
                if let Some(ref mut p) = self.cached_player {
                    p.volume = (restore as f64) / 100.0;
                }
            } else {
                let save = if cur_vol > 0 { cur_vol } else { 50 };
                MprisService::global().set_volume_pct(&cfg.player_pref, 0);
                dial_stitch_registry().update_mpris_vol_state(&self.device_key, 0, true, Some(save));
                if let Some(ref mut p) = self.cached_player {
                    p.volume = 0.0;
                }
            }
        } else {
            let (kind, tid) = self.effective_pw_target();
            if !self.pw_service.is_target_excluded(kind, &tid) {
                self.pw_service.toggle_mute(kind, &tid);
                self.cached_pw_status = self.pw_service.resolve_target(kind, &tid);
                self.last_pw_ver = self.pw_service.version();
            }
        }
        dial_stitch_registry().arm_volume_hud(&self.device_key);
        dial_stitch_registry().set_flash(&self.device_key, FlashControl::Mute);
        self.last_sig.clear();
        ctx.mark_dirty();
    }

    fn sync_dial_stitch_registration(&mut self, ctx: &ActionContext) {
        self.device_key = ctx.device_key.to_string();
        self.slot_dial = parse_dial_slot_idx(ctx.slot);

        let grid_cols = ctx
            .available_decks
            .iter()
            .find(|d| d.device_key == ctx.device_key)
            .map(|d| d.grid_cols)
            .unwrap_or(4);
        let (left_d, right_d) = middle_dial_indices(grid_cols);

        let eligible = self.surface == SlotSurface::Dial
            && self.auto_dial_stitch
            && !self.device_key.is_empty()
            && self
                .slot_dial
                .map(|d| d == left_d || d == right_d)
                .unwrap_or(false);

        if eligible {
            let d = self.slot_dial.unwrap();
            if let Some(prev_d) = self.registered_dial {
                if prev_d != d || self.registered_dial_device != self.device_key {
                    dial_stitch_registry().remove(
                        &self.registered_dial_device,
                        prev_d,
                        self.instance_id,
                    );
                }
            }
            self.registered_dial_device = self.device_key.clone();
            self.registered_dial = Some(d);
            dial_stitch_registry().upsert(
                &self.device_key,
                d,
                left_d,
                right_d,
                DialStitchEntry {
                    instance_id: self.instance_id,
                    config: self.own_dial_master_config(),
                },
            );
            let (st, ver) = dial_stitch_registry().lookup(&self.device_key, d);
            self.stitched_dial = st;
            self.seen_dial_ver = ver;
        } else {
            if let Some(prev_d) = self.registered_dial.take() {
                dial_stitch_registry().remove(
                    &self.registered_dial_device,
                    prev_d,
                    self.instance_id,
                );
                self.registered_dial_device.clear();
            }
            self.stitched_dial = None;
            self.seen_dial_ver = dial_stitch_registry().version(&self.device_key);
        }
        self.sync_pw_lease();
    }

    fn sync_grid_registration(&mut self, ctx: &ActionContext) {
        self.device_key = ctx.device_key.to_string();
        self.slot_key = parse_key_slot_idx(ctx.slot);

        let (grid_rows, grid_cols) = ctx
            .available_decks
            .iter()
            .find(|d| d.device_key == ctx.device_key)
            .map(|d| (d.grid_rows, d.grid_cols))
            .unwrap_or((0, 0));

        let eligible = self.surface == SlotSurface::Key
            && self.mode_idx == 6
            && self.auto_grid
            && !self.device_key.is_empty()
            && grid_rows >= 2
            && grid_cols >= 2
            && self.slot_key.is_some();

        if eligible {
            let k = self.slot_key.unwrap();
            if let Some(prev_k) = self.registered_key {
                if prev_k != k || self.registered_device != self.device_key {
                    grid_registry().remove(&self.registered_device, prev_k, self.instance_id);
                }
            }
            self.registered_device = self.device_key.clone();
            self.registered_key = Some(k);
            grid_registry().upsert(
                &self.device_key,
                k,
                grid_rows,
                grid_cols,
                GridTileEntry {
                    instance_id: self.instance_id,
                    player_pref: self.player_pref.clone(),
                    show_art: self.show_art_backdrop,
                    accent_color: self.accent_color.clone(),
                },
            );
            let (st, ver) = grid_registry().lookup(&self.device_key, k);
            self.stitched_tile = st;
            self.seen_layout_ver = ver;
        } else {
            if let Some(prev_k) = self.registered_key.take() {
                grid_registry().remove(&self.registered_device, prev_k, self.instance_id);
                self.registered_device.clear();
            }
            self.stitched_tile = None;
            self.seen_layout_ver = grid_registry().version(&self.device_key);
        }
    }

    fn sync_from_settings(&mut self, ctx: &ActionContext) {
        self.surface = ctx.surface;
        self.mode_idx = ctx.get_usize("mode", 0).min(MEDIA_MODES.len() - 1);
        self.dial_rotate_mode = ctx
            .get_usize("dial_rotate_mode", 0)
            .min(DIAL_ROTATE_MODES.len() - 1);
        self.dial_layout = ctx
            .get_usize("dial_layout", 0)
            .min(DIAL_CARD_LAYOUTS.len() - 1);
        self.show_progress = ctx.get_bool("show_progress", true);
        self.player_pref = ctx.get_str("player", "Auto (Active Player)");
        self.show_art_backdrop = ctx.get_bool("show_art", true);
        self.show_track_info = ctx.get_bool("show_track_info", true);
        self.auto_grid = ctx.get_bool("auto_grid", true);
        self.auto_dial_stitch = ctx.get_bool("auto_dial_stitch", true);
        self.stitch_album_backdrop = ctx.get_bool("stitch_album_backdrop", false);
        self.stitch_bg_opacity = ctx.get_usize("stitch_bg_opacity", 100).min(100) as u8;
        self.stitch_volume_source =
            DialVolumeSource::from_str(&ctx.get_str("stitch_volume_source", "auto"));
        self.stitch_pw_target_kind =
            TargetKind::from_str(&ctx.get_str("stitch_pw_target_kind", "sink"));
        let def_pw_tid = if self.stitch_pw_target_kind == TargetKind::Source {
            DEFAULT_SOURCE_TOKEN
        } else {
            DEFAULT_SINK_TOKEN
        };
        self.stitch_pw_target_id = ctx.get_str("stitch_pw_target_id", def_pw_tid);
        self.stitch_pw_app_name = ctx.get_str("stitch_pw_app_name", "Spotify");
        self.stitch_vol_step_pct = (ctx.get_usize("stitch_vol_step_pct", 5) as i32).clamp(1, 25);
        self.stitch_vol_max_pct = if ctx.get_usize("stitch_vol_max_pct", 100) >= 150 {
            150
        } else {
            100
        };
        self.accent_color = ctx.get_str("accent_color", "#9146ff");
        self.sync_grid_registration(ctx);
        self.sync_dial_stitch_registration(ctx);
    }

    fn trigger_flash(&mut self, ctrl: FlashControl, ctx: &mut ActionContext) {
        self.flash_control = ctrl;
        self.flash_until = Some(Instant::now() + Duration::from_millis(420));
        if self.stitched_dial.is_some() {
            dial_stitch_registry().set_flash(&self.device_key, ctrl);
        }
        ctx.mark_dirty();
    }

    fn active_flash(&self) -> FlashControl {
        if self.stitched_dial.is_some() {
            let rt = dial_stitch_registry().runtime_snapshot(&self.device_key);
            if let Some(until) = rt.flash_until {
                if Instant::now() < until {
                    return rt.flash_control;
                }
            }
        }
        if let Some(until) = self.flash_until {
            if Instant::now() < until {
                return self.flash_control;
            }
        }
        FlashControl::None
    }

    fn toggle_play_pause(&mut self, ctx: &mut ActionContext) {
        let eff_player = self.effective_player_pref().to_string();
        MprisService::global().invoke_transport(&eff_player, "PlayPause");
        if let Some(ref mut p) = self.cached_player {
            p.status = if p.status == "Playing" {
                "Paused".to_string()
            } else {
                "Playing".to_string()
            };
            p.polled_at = Instant::now();
        }
        self.trigger_flash(FlashControl::PlayPause, ctx);
    }

    fn skip_track(&mut self, forward: bool, ctx: &mut ActionContext) {
        let method = if forward { "Next" } else { "Previous" };
        let eff_player = self.effective_player_pref().to_string();
        MprisService::global().invoke_transport(&eff_player, method);
        self.trigger_flash(
            if forward {
                FlashControl::Next
            } else {
                FlashControl::Prev
            },
            ctx,
        );
    }

    fn refresh_snapshot(&mut self, ctx: &mut ActionContext) {
        self.surface = ctx.surface;
        let prev_stitched = self.stitched_tile.clone();
        if self.surface == SlotSurface::Key && self.mode_idx == 6 && self.auto_grid {
            if let Some(k) = self.slot_key.or_else(|| parse_key_slot_idx(ctx.slot)) {
                let (st, ver) = grid_registry().lookup(&self.device_key, k);
                self.stitched_tile = st;
                self.seen_layout_ver = ver;
            }
        } else {
            self.stitched_tile = None;
            self.seen_layout_ver = grid_registry().version(&self.device_key);
        }

        let prev_dial_stitched = self.stitched_dial.clone();
        if self.surface == SlotSurface::Dial && self.auto_dial_stitch {
            if let Some(d) = self.slot_dial.or_else(|| parse_dial_slot_idx(ctx.slot)) {
                let (st, ver) = dial_stitch_registry().lookup(&self.device_key, d);
                self.stitched_dial = st;
                self.seen_dial_ver = ver;
            }
        } else {
            self.stitched_dial = None;
            self.seen_dial_ver = dial_stitch_registry().version(&self.device_key);
        }
        self.sync_pw_lease();

        if self.stitched_tile != prev_stitched || self.stitched_dial != prev_dial_stitched {
            ctx.push(HostCommand::RefreshConfigRows);
        }

        if self.pw_acquired {
            let (kind, tid) = self.effective_pw_target();
            self.last_pw_ver = self.pw_service.version();
            self.cached_pw_status = self.pw_service.resolve_target(kind, &tid);
        }

        let eff_player = self.effective_player_pref().to_string();
        let eff_show_art = self.effective_show_art();
        let eff_accent = self.effective_accent_color().to_string();

        let svc = MprisService::global();
        self.last_mpris_ver = svc.version();
        let resolved = svc.resolve_player(&eff_player);
        let (p_opt, art_opt) = match resolved {
            Some((p, a)) => (Some(p), a),
            None => (None, None),
        };

        let flash_expired = self
            .flash_until
            .map(|u| Instant::now() >= u)
            .unwrap_or(false);
        if flash_expired {
            self.flash_control = FlashControl::None;
            self.flash_until = None;
        }

        let vol_hud_active = self.stitched_dial.is_some()
            && dial_stitch_registry().is_volume_hud_active(&self.device_key);
        let hud_expired = self.was_vol_hud_active && !vol_hud_active;
        self.was_vol_hud_active = vol_hud_active;

        let pos_sec = p_opt
            .as_ref()
            .map(|p| p.estimated_position_us() / 1_000_000)
            .unwrap_or(-1);
        let len_sec = p_opt.as_ref().map(|p| p.length_us / 1_000_000).unwrap_or(-1);

        self.cached_player = p_opt.clone();
        self.cached_art = art_opt.clone();

        // On a Dial card, include elapsed second, art_url, flash, & Volume HUD state in signature
        let sig = if self.surface == SlotSurface::Dial {
            if let Some(ref sd) = self.stitched_dial {
                let (vol_pct, vol_max, vol_muted, _, _) = self.resolve_stitched_volume();
                format!(
                    "dial_stitch:{}:{:?}:{:?}:{:?}:{:?}:{:?}:{:?}:{}:{}:{}:{:?}:{}:{}:{}:{}:{}:{}:{}:{}",
                    sd.is_left,
                    p_opt.as_ref().map(|p| &p.identity),
                    p_opt.as_ref().map(|p| &p.status),
                    p_opt.as_ref().map(|p| &p.title),
                    p_opt.as_ref().map(|p| &p.artist),
                    p_opt.as_ref().map(|p| &p.album),
                    p_opt.as_ref().map(|p| &p.art_url),
                    art_opt.is_some(),
                    pos_sec,
                    len_sec,
                    self.active_flash(),
                    sd.master_config.album_backdrop,
                    sd.master_config.show_progress,
                    sd.master_config.bg_opacity,
                    eff_accent,
                    vol_hud_active,
                    vol_pct,
                    vol_max,
                    vol_muted,
                )
            } else {
                format!(
                    "dial:{:?}:{:?}:{:?}:{:?}:{}:{}:{}:{:?}:{}:{}:{}",
                    p_opt.as_ref().map(|p| &p.status),
                    p_opt.as_ref().map(|p| &p.title),
                    p_opt.as_ref().map(|p| &p.artist),
                    p_opt.as_ref().map(|p| &p.art_url),
                    art_opt.is_some(),
                    pos_sec,
                    len_sec,
                    self.active_flash(),
                    self.dial_layout,
                    self.show_progress,
                    self.accent_color,
                )
            }
        } else {
            format!(
                "key:{}:{:?}:{:?}:{:?}:{:?}:{}:{}:{}:{}:{:?}",
                self.mode_idx,
                p_opt.as_ref().map(|p| &p.status),
                p_opt.as_ref().map(|p| &p.title),
                p_opt.as_ref().map(|p| &p.artist),
                p_opt.as_ref().map(|p| &p.art_url),
                art_opt.is_some(),
                eff_show_art,
                self.show_track_info,
                eff_accent,
                self.stitched_tile,
            )
        };

        if sig != self.last_sig || flash_expired || hud_expired {
            self.last_sig = sig;
            // Standalone 1x1 Track Info with `show_track_info = true` displays Artist (Top) & Track Name (Bottom).
            // Stitched 2x2 / 3x3 grids always render pure unobstructed album art (zero text labels).
            let want_labels = self.surface == SlotSurface::Key
                && self.mode_idx == 6
                && self.stitched_tile.is_none()
                && self.show_track_info;
            if want_labels {
                self.labels_cleared = false;
                let title = p_opt
                    .as_ref()
                    .map(|p| p.title.clone())
                    .filter(|t| !t.is_empty())
                    .unwrap_or_else(|| "No Media".to_string());
                let artist = p_opt
                    .as_ref()
                    .map(|p| p.artist.clone())
                    .unwrap_or_default();
                ctx.push(HostCommand::SetLabel {
                    position: LabelPos::Top,
                    text: artist,
                    font_size: Some(10),
                    color: Some("#d4d4d8".to_string()),
                });
                ctx.push(HostCommand::SetLabel {
                    position: LabelPos::Bottom,
                    text: title,
                    font_size: Some(11),
                    color: Some("#ffffff".to_string()),
                });
            } else if !self.labels_cleared {
                // On Dial cards, non-TrackInfo keys, disabled Track Info, or stitched pure-art grids, clear label overlays cleanly
                self.labels_cleared = true;
                ctx.push(HostCommand::SetLabel {
                    position: LabelPos::Top,
                    text: String::new(),
                    font_size: None,
                    color: None,
                });
                ctx.push(HostCommand::SetLabel {
                    position: LabelPos::Bottom,
                    text: String::new(),
                    font_size: None,
                    color: None,
                });
            }
            ctx.mark_dirty();
        }
    }

    /// Renders the seamless 400×100px wide Stitched 2-Dial Media Player canvas (TouchPulse-inspired
    /// Option A layout: large 76×76 album art left, generous Title + Artist · Album right, centered
    /// progress bar with inline start/end timestamps, and an on-demand 3-second Volume Bar HUD that
    /// replaces the progress bar whenever Dial 3 adjusts volume or toggles mute).
    fn render_stitched_dial_card(
        &self,
        cr: &cairo::Context,
        w: f64,
        h: f64,
        st: &StitchedDialInfo,
    ) {
        let full_w = w * 2.0;
        let s = (full_w / 400.0).min(h / 100.0);
        let cfg = &st.master_config;
        let (ar, ag, ab) = parse_hex(&cfg.accent_color).unwrap_or((0.569, 0.275, 1.0));
        let is_playing = self
            .cached_player
            .as_ref()
            .map(|p| p.status == "Playing")
            .unwrap_or(false);

        let title = self
            .cached_player
            .as_ref()
            .map(|p| p.title.as_str())
            .filter(|t| !t.is_empty())
            .unwrap_or("No Media");
        let artist = self
            .cached_player
            .as_ref()
            .map(|p| p.artist.as_str())
            .unwrap_or("");
        let album = self
            .cached_player
            .as_ref()
            .map(|p| p.album.as_str())
            .unwrap_or("");
        let sub_meta = match (!artist.is_empty(), !album.is_empty()) {
            (true, true) => format!("{artist} · {album}"),
            (true, false) => artist.to_string(),
            (false, true) => album.to_string(),
            (false, false) => String::new(),
        };
        let player_badge = self
            .cached_player
            .as_ref()
            .map(|p| p.identity.as_str())
            .filter(|id| !id.is_empty())
            .unwrap_or("");
        let (pos_us, len_us) = self
            .cached_player
            .as_ref()
            .map(|p| (p.estimated_position_us(), p.length_us))
            .unwrap_or((0, 0));
        let (vol_pct, vol_max, vol_muted, _, _) = self.resolve_stitched_volume();
        let vol_hud_active = dial_stitch_registry().is_volume_hud_active(&self.device_key);

        let _ = cr.save();
        cr.rectangle(0.0, 0.0, w, h);
        cr.clip();
        if !st.is_left {
            cr.translate(-w, 0.0);
        }

        let pad = 2.0 * s;
        let cw = full_w - pad * 2.0;
        let ch = h - pad * 2.0;
        let card_r = 10.0 * s;
        let bg_alpha = (cfg.bg_opacity.min(100) as f64) / 100.0;
        let use_shadow = cfg.album_backdrop || bg_alpha < 0.72;

        // 1. Unified 400×100 rounded card container
        if cfg.album_backdrop {
            // Optional Full Art Backdrop style (disabled by default) with lush Gaussian blur
            if let Some(ref art) = self.cached_art {
                paint_cached_art_blurred(cr, art, pad, pad, cw, ch, card_r);
                draw_rounded_rect(cr, pad, pad, cw, ch, card_r);
                let scrim = cairo::LinearGradient::new(pad, 0.0, pad + cw, 0.0);
                scrim.add_color_stop_rgba(0.0, 0.05, 0.05, 0.09, 0.50);
                scrim.add_color_stop_rgba(0.55, 0.05, 0.05, 0.09, 0.60);
                scrim.add_color_stop_rgba(1.0, 0.04, 0.04, 0.08, 0.66);
                let _ = cr.set_source(&scrim);
                let _ = cr.fill();
            } else {
                draw_rounded_rect(cr, pad, pad, cw, ch, card_r);
                cr.set_source_rgba(22.0 / 255.0, 22.0 / 255.0, 30.0 / 255.0, 0.94);
                let _ = cr.fill();
            }
        } else if bg_alpha > 0.005 {
            // Default Split Cover style (supports 0%–100% background opacity over touchstrip wallpapers)
            draw_rounded_rect(cr, pad, pad, cw, ch, card_r);
            cr.set_source_rgba(22.0 / 255.0, 22.0 / 255.0, 28.0 / 255.0, bg_alpha);
            let _ = cr.fill();
        }

        // Outer unified border glow
        if cfg.album_backdrop || bg_alpha > 0.005 || is_playing || vol_hud_active {
            draw_rounded_rect(cr, pad, pad, cw, ch, card_r);
            if vol_hud_active && vol_muted {
                cr.set_source_rgba(239.0 / 255.0, 68.0 / 255.0, 68.0 / 255.0, 0.80);
                cr.set_line_width(1.5 * s);
            } else if is_playing || vol_hud_active {
                cr.set_source_rgba(ar, ag, ab, 0.65);
                cr.set_line_width(1.4 * s);
            } else {
                cr.set_source_rgba(1.0, 1.0, 1.0, 0.12 * bg_alpha.max(0.25));
                cr.set_line_width(1.1 * s);
            }
            let _ = cr.stroke();
        }

        // 2. Left Column: Large Crisp 76×76 Square Album Cover (no cluttered on-screen transport buttons)
        let art_x = 12.0 * s;
        let art_y = 12.0 * s;
        let art_sz = 76.0 * s;
        if let Some(ref art) = self.cached_art {
            paint_cached_art(cr, art, art_x, art_y, art_sz, art_sz, 8.0 * s);
            draw_rounded_rect(cr, art_x, art_y, art_sz, art_sz, 8.0 * s);
            cr.set_source_rgba(1.0, 1.0, 1.0, 0.18);
            cr.set_line_width(1.0 * s);
            let _ = cr.stroke();
        } else {
            draw_rounded_rect(cr, art_x, art_y, art_sz, art_sz, 8.0 * s);
            cr.set_source_rgba(ar, ag, ab, 0.22);
            let _ = cr.fill_preserve();
            cr.set_source_rgba(ar, ag, ab, 0.45);
            cr.set_line_width(1.0 * s);
            let _ = cr.stroke();
            draw_transport_glyph(
                cr,
                art_x + art_sz * 0.5,
                art_y + art_sz * 0.5,
                art_sz * 0.22,
                0,
                is_playing,
                (0.94, 0.94, 1.0),
            );
        }

        // 3. Full-Width Right Area (x = 100..386 -> 286px wide!)
        let info_x = 100.0 * s;
        let right_edge = 386.0 * s;
        let info_w = right_edge - info_x;
        let show_bottom_bar = vol_hud_active || cfg.show_progress;

        // Top-right compact status / player pill (plus subtle crimson mute badge whenever muted)
        let mut title_right = right_edge;
        if !player_badge.is_empty() || vol_muted {
            let pill_h = 16.0 * s;
            let pill_y = 11.0 * s;
            let pill_label = if !player_badge.is_empty() {
                player_badge
            } else {
                "Muted"
            };
            let est_w = ((pill_label.chars().count() as f64) * 5.6 * s + 22.0 * s)
                .clamp(46.0 * s, 94.0 * s);
            let pill_x = right_edge - est_w;
            title_right = pill_x - 8.0 * s;

            draw_rounded_rect(cr, pill_x, pill_y, est_w, pill_h, pill_h * 0.5);
            if vol_muted {
                cr.set_source_rgba(239.0 / 255.0, 68.0 / 255.0, 68.0 / 255.0, 0.24);
            } else {
                cr.set_source_rgba(1.0, 1.0, 1.0, 0.11);
            }
            let _ = cr.fill();

            if vol_muted {
                draw_speaker_glyph(
                    cr,
                    pill_x + 9.0 * s,
                    pill_y + pill_h * 0.5,
                    10.5 * s,
                    true,
                    (248.0 / 255.0, 113.0 / 255.0, 113.0 / 255.0),
                );
            } else {
                if is_playing {
                    cr.set_source_rgba(ar, ag, ab, 0.98);
                } else {
                    cr.set_source_rgba(0.76, 0.78, 0.85, 0.80);
                }
                cr.arc(
                    pill_x + 8.0 * s,
                    pill_y + pill_h * 0.5,
                    2.8 * s,
                    0.0,
                    2.0 * std::f64::consts::PI,
                );
                let _ = cr.fill();
            }

            draw_cairo_text(
                cr,
                pill_label,
                pill_x + 15.5 * s,
                pill_y + 2.0 * s,
                9.2 * s,
                if vol_muted {
                    (252.0 / 255.0, 165.0 / 255.0, 165.0 / 255.0)
                } else {
                    (0.92, 0.93, 0.98)
                },
                false,
                pango::Alignment::Left,
                est_w - 19.0 * s,
            );
        }

        // Larger Bold Song Title
        let title_y = if show_bottom_bar { 9.0 * s } else { 22.0 * s };
        let title_sz = 18.5 * s;
        let title_w = (title_right - info_x).max(80.0 * s);
        if use_shadow {
            draw_cairo_text(
                cr,
                title,
                info_x,
                title_y + 1.2 * s,
                title_sz,
                (0.0, 0.0, 0.0),
                true,
                pango::Alignment::Left,
                title_w,
            );
        }
        draw_cairo_text(
            cr,
            title,
            info_x,
            title_y,
            title_sz,
            (1.0, 1.0, 1.0),
            true,
            pango::Alignment::Left,
            title_w,
        );

        // Larger Artist · Album line spanning the full 286px width
        if !sub_meta.is_empty() {
            let sub_y = title_y + 25.0 * s;
            let sub_sz = 13.2 * s;
            if use_shadow {
                draw_cairo_text(
                    cr,
                    &sub_meta,
                    info_x,
                    sub_y + 1.0 * s,
                    sub_sz,
                    (0.0, 0.0, 0.0),
                    false,
                    pango::Alignment::Left,
                    info_w,
                );
            }
            draw_cairo_text(
                cr,
                &sub_meta,
                info_x,
                sub_y,
                sub_sz,
                (0.84, 0.85, 0.95),
                false,
                pango::Alignment::Left,
                info_w,
            );
        }

        // 4. Centered Lower Band (y ~ 68..76): On-Demand 3s Volume Bar HUD OR Inline Progress Bar
        let bar_cy = 72.5 * s;
        if vol_hud_active {
            // TouchPulse-style temporary Volume HUD bar: [🔊]  ━━━━━━━━━●━━  78%
            let spk_cx = info_x + 9.0 * s;
            let spk_rgb = if vol_muted {
                (239.0 / 255.0, 68.0 / 255.0, 68.0 / 255.0)
            } else {
                (0.97, 0.98, 1.0)
            };
            draw_speaker_glyph(cr, spk_cx, bar_cy, 17.5 * s, vol_muted, spk_rgb);

            let vol_txt = if vol_muted {
                "MUTE".to_string()
            } else {
                format!("{vol_pct}%")
            };
            let vol_rgb = if vol_muted {
                (239.0 / 255.0, 68.0 / 255.0, 68.0 / 255.0)
            } else if vol_pct > 100 {
                (251.0 / 255.0, 191.0 / 255.0, 36.0 / 255.0)
            } else {
                (1.0, 1.0, 1.0)
            };
            let pct_w = 46.0 * s;
            let pct_x = right_edge - pct_w;
            let pct_sz = 13.8 * s;
            let pct_y = bar_cy - pct_sz * 0.64;
            if use_shadow {
                draw_cairo_text(
                    cr,
                    &vol_txt,
                    pct_x,
                    pct_y + 1.0 * s,
                    pct_sz,
                    (0.0, 0.0, 0.0),
                    true,
                    pango::Alignment::Right,
                    pct_w,
                );
            }
            draw_cairo_text(
                cr,
                &vol_txt,
                pct_x,
                pct_y,
                pct_sz,
                vol_rgb,
                true,
                pango::Alignment::Right,
                pct_w,
            );

            let vbar_x = info_x + 26.0 * s;
            let vbar_w = (pct_x - 10.0 * s - vbar_x).max(60.0 * s);
            let vbar_h = 8.0 * s;
            let vbar_y = bar_cy - vbar_h * 0.5;
            let vbar_r = vbar_h * 0.5;
            let v_frac = if vol_muted {
                0.0
            } else {
                (vol_pct.clamp(0, vol_max) as f64) / (vol_max.max(100) as f64)
            };

            // Recessed track + subtle dark halo for crisp contrast over blurred album art
            draw_rounded_rect(cr, vbar_x, vbar_y, vbar_w, vbar_h, vbar_r);
            cr.set_source_rgba(0.0, 0.0, 0.0, 0.36);
            let _ = cr.fill();
            draw_rounded_rect(cr, vbar_x, vbar_y, vbar_w, vbar_h, vbar_r);
            cr.set_source_rgba(1.0, 1.0, 1.0, 0.20);
            let _ = cr.fill();

            if v_frac > 0.004 {
                let vw = (vbar_w * v_frac).max(vbar_h).min(vbar_w);
                draw_rounded_rect(cr, vbar_x, vbar_y, vw, vbar_h, vbar_r);
                if vol_pct > 100 {
                    cr.set_source_rgba(245.0 / 255.0, 158.0 / 255.0, 11.0 / 255.0, 0.98);
                } else {
                    cr.set_source_rgba(ar, ag, ab, 0.98);
                }
                let _ = cr.fill();

                cr.set_source_rgb(1.0, 1.0, 1.0);
                cr.arc(
                    vbar_x + vw - vbar_r.min(vw * 0.5),
                    bar_cy,
                    vbar_h * 0.62,
                    0.0,
                    2.0 * std::f64::consts::PI,
                );
                let _ = cr.fill();
            }
        } else if cfg.show_progress {
            // Centered Inline Progress Bar:  1:42  ━━━━━━━━●━━━━━━━━━━  4:03
            let (left_lbl, right_lbl, frac) = if len_us > 0 {
                let f = (pos_us as f64 / len_us as f64).clamp(0.0, 1.0);
                (format_time_us(pos_us), format_time_us(len_us), f)
            } else if is_playing {
                (format_time_us(pos_us), "LIVE".to_string(), 1.0)
            } else {
                ("0:00".to_string(), "--:--".to_string(), 0.0)
            };

            let time_sz = 10.8 * s;
            let time_y = bar_cy - time_sz * 0.65;
            let left_time_w = if left_lbl.len() > 5 { 44.0 * s } else { 34.0 * s };
            let right_time_w = if right_lbl.len() > 5 { 44.0 * s } else { 34.0 * s };

            if use_shadow {
                draw_cairo_text(
                    cr,
                    &left_lbl,
                    info_x,
                    time_y + 1.0 * s,
                    time_sz,
                    (0.0, 0.0, 0.0),
                    false,
                    pango::Alignment::Left,
                    left_time_w,
                );
                draw_cairo_text(
                    cr,
                    &right_lbl,
                    right_edge - right_time_w,
                    time_y + 1.0 * s,
                    time_sz,
                    (0.0, 0.0, 0.0),
                    false,
                    pango::Alignment::Right,
                    right_time_w,
                );
            }
            draw_cairo_text(
                cr,
                &left_lbl,
                info_x,
                time_y,
                time_sz,
                (0.88, 0.90, 0.97),
                false,
                pango::Alignment::Left,
                left_time_w,
            );
            draw_cairo_text(
                cr,
                &right_lbl,
                right_edge - right_time_w,
                time_y,
                time_sz,
                (0.80, 0.82, 0.92),
                false,
                pango::Alignment::Right,
                right_time_w,
            );

            let bar_x = info_x + left_time_w + 6.0 * s;
            let bar_w = (right_edge - right_time_w - 6.0 * s - bar_x).max(60.0 * s);
            let bar_h = 6.0 * s;
            let bar_y = bar_cy - bar_h * 0.5;
            let bar_r = bar_h * 0.5;

            draw_rounded_rect(cr, bar_x, bar_y, bar_w, bar_h, bar_r);
            cr.set_source_rgba(0.0, 0.0, 0.0, 0.34);
            let _ = cr.fill();
            draw_rounded_rect(cr, bar_x, bar_y, bar_w, bar_h, bar_r);
            cr.set_source_rgba(1.0, 1.0, 1.0, 0.22);
            let _ = cr.fill();

            if frac > 0.0 {
                let fill_w = (bar_w * frac).max(bar_h).min(bar_w);
                draw_rounded_rect(cr, bar_x, bar_y, fill_w, bar_h, bar_r);
                cr.set_source_rgba(ar, ag, ab, 0.98);
                let _ = cr.fill();

                cr.set_source_rgb(1.0, 1.0, 1.0);
                cr.arc(
                    bar_x + fill_w - bar_r.min(fill_w * 0.5),
                    bar_cy,
                    bar_h * 0.68,
                    0.0,
                    2.0 * std::f64::consts::PI,
                );
                let _ = cr.fill();
            }
        }

        let _ = cr.restore();
    }

    fn render_dial_card(&self, cr: &cairo::Context, w: f64, h: f64) {
        let (ar, ag, ab) = parse_hex(&self.accent_color).unwrap_or((0.569, 0.275, 1.0));
        let is_playing = self
            .cached_player
            .as_ref()
            .map(|p| p.status == "Playing")
            .unwrap_or(false);
        let flash = self.active_flash();

        let title = self
            .cached_player
            .as_ref()
            .map(|p| p.title.as_str())
            .filter(|t| !t.is_empty())
            .unwrap_or("No Media");
        let artist = self
            .cached_player
            .as_ref()
            .map(|p| p.artist.as_str())
            .unwrap_or("");
        let (pos_us, len_us) = self
            .cached_player
            .as_ref()
            .map(|p| (p.estimated_position_us(), p.length_us))
            .unwrap_or((0, 0));

        let (content_x, content_w) = if self.dial_layout == 0 {
            // FULL ART BACKDROP: album art fills the entire designated 200x100 segment
            if let Some(ref art) = self.cached_art {
                paint_cached_art(cr, art, 0.0, 0.0, w, h, 0.0);
                // Multi-stop dark scrim guarantees crisp white typography & controls on any cover
                let scrim = cairo::LinearGradient::new(0.0, 0.0, 0.0, h);
                scrim.add_color_stop_rgba(0.0, 0.04, 0.04, 0.07, 0.62);
                scrim.add_color_stop_rgba(0.42, 0.04, 0.04, 0.07, 0.44);
                scrim.add_color_stop_rgba(0.75, 0.04, 0.04, 0.07, 0.72);
                scrim.add_color_stop_rgba(1.0, 0.03, 0.03, 0.06, 0.90);
                let _ = cr.set_source(&scrim);
                cr.rectangle(0.0, 0.0, w, h);
                let _ = cr.fill();
            }
            (8.0, (w - 16.0).max(40.0))
        } else {
            // SPLIT COVER LAYOUT: crisp square album cover left + rich controls right
            let pad = (h * 0.09).clamp(5.0, 10.0);
            let art_sz = (h - pad * 2.0).max(24.0);
            if let Some(ref art) = self.cached_art {
                paint_cached_art(cr, art, pad, pad, art_sz, art_sz, 7.0);
            } else {
                draw_rounded_rect(cr, pad, pad, art_sz, art_sz, 7.0);
                cr.set_source_rgba(ar, ag, ab, 0.22);
                let _ = cr.fill();
                draw_transport_glyph(
                    cr,
                    pad + art_sz / 2.0,
                    pad + art_sz / 2.0,
                    art_sz * 0.24,
                    0,
                    is_playing,
                    (0.92, 0.92, 0.98),
                );
            }
            let cx = pad + art_sz + 8.0;
            (cx, (w - cx - 8.0).max(40.0))
        };

        // 1. Track Title & Artist (Top Band)
        let title_sz = (h * 0.145).clamp(10.0, 15.0);
        let artist_sz = (h * 0.110).clamp(8.5, 11.5);
        let align = if self.dial_layout == 0 {
            pango::Alignment::Center
        } else {
            pango::Alignment::Left
        };
        draw_cairo_text(
            cr,
            title,
            content_x,
            h * 0.06,
            title_sz,
            (1.0, 1.0, 1.0),
            true,
            align,
            content_w,
        );
        if !artist.is_empty() {
            draw_cairo_text(
                cr,
                artist,
                content_x,
                h * 0.06 + title_sz * 1.24,
                artist_sz,
                (0.82, 0.82, 0.90),
                false,
                align,
                content_w,
            );
        }

        // 2. Interactive Transport Controls Strip: [ ⏮ ]  [ ⏯ ]  [ ⏭ ]
        let ctrl_cy = if self.show_progress { h * 0.56 } else { h * 0.62 };
        let center_x = content_x + content_w * 0.50;
        let side_offset = (content_w * 0.26).clamp(24.0, 48.0);
        let prev_x = center_x - side_offset;
        let next_x = center_x + side_offset;
        let play_r = (h * 0.145).clamp(10.0, 16.0);
        let side_r = (h * 0.115).clamp(8.0, 13.0);

        // Previous button pill
        let prev_active = flash == FlashControl::Prev;
        cr.set_source_rgba(
            if prev_active { ar } else { 1.0 },
            if prev_active { ag } else { 1.0 },
            if prev_active { ab } else { 1.0 },
            if prev_active { 0.85 } else { 0.14 },
        );
        cr.arc(prev_x, ctrl_cy, side_r, 0.0, 2.0 * std::f64::consts::PI);
        let _ = cr.fill();
        draw_transport_glyph(
            cr,
            prev_x,
            ctrl_cy,
            side_r * 0.56,
            4,
            false,
            (0.96, 0.96, 1.0),
        );

        // Play/Pause center pill (accent glow when Playing or flashed)
        let play_highlight = is_playing || flash == FlashControl::PlayPause;
        if play_highlight {
            cr.set_source_rgba(ar, ag, ab, 0.92);
        } else {
            cr.set_source_rgba(1.0, 1.0, 1.0, 0.20);
        }
        cr.arc(center_x, ctrl_cy, play_r, 0.0, 2.0 * std::f64::consts::PI);
        let _ = cr.fill();
        if !play_highlight {
            cr.set_source_rgba(1.0, 1.0, 1.0, 0.35);
            cr.set_line_width(1.2);
            cr.arc(center_x, ctrl_cy, play_r, 0.0, 2.0 * std::f64::consts::PI);
            let _ = cr.stroke();
        }
        draw_transport_glyph(
            cr,
            center_x,
            ctrl_cy,
            play_r * 0.56,
            0,
            is_playing,
            (1.0, 1.0, 1.0),
        );

        // Next button pill
        let next_active = flash == FlashControl::Next;
        cr.set_source_rgba(
            if next_active { ar } else { 1.0 },
            if next_active { ag } else { 1.0 },
            if next_active { ab } else { 1.0 },
            if next_active { 0.85 } else { 0.14 },
        );
        cr.arc(next_x, ctrl_cy, side_r, 0.0, 2.0 * std::f64::consts::PI);
        let _ = cr.fill();
        draw_transport_glyph(
            cr,
            next_x,
            ctrl_cy,
            side_r * 0.56,
            3,
            false,
            (0.96, 0.96, 1.0),
        );

        // 3. Bottom Progress Bar + Elapsed / Total Time
        if self.show_progress {
            let bar_h = (h * 0.055).clamp(3.5, 6.0);
            let bar_y = h - bar_h - (h * 0.075).clamp(5.0, 9.0);
            let time_sz = (h * 0.095).clamp(7.5, 10.5);
            let time_y = bar_y - time_sz * 1.25;

            let (left_lbl, right_lbl, frac) = if len_us > 0 {
                let f = (pos_us as f64 / len_us as f64).clamp(0.0, 1.0);
                (format_time_us(pos_us), format_time_us(len_us), f)
            } else if is_playing {
                (format_time_us(pos_us), "LIVE".to_string(), 1.0)
            } else {
                ("0:00".to_string(), "--:--".to_string(), 0.0)
            };

            draw_cairo_text(
                cr,
                &left_lbl,
                content_x,
                time_y,
                time_sz,
                (0.86, 0.86, 0.94),
                false,
                pango::Alignment::Left,
                content_w * 0.5,
            );
            draw_cairo_text(
                cr,
                &right_lbl,
                content_x + content_w * 0.5,
                time_y,
                time_sz,
                (0.76, 0.76, 0.86),
                false,
                pango::Alignment::Right,
                content_w * 0.5,
            );

            // Track background
            let r = bar_h / 2.0;
            draw_rounded_rect(cr, content_x, bar_y, content_w, bar_h, r);
            cr.set_source_rgba(1.0, 1.0, 1.0, 0.22);
            let _ = cr.fill();

            // Active fill + subtle head dot
            if frac > 0.0 {
                let fill_w = (content_w * frac).max(bar_h).min(content_w);
                draw_rounded_rect(cr, content_x, bar_y, fill_w, bar_h, r);
                cr.set_source_rgba(ar, ag, ab, 0.98);
                let _ = cr.fill();

                cr.set_source_rgb(1.0, 1.0, 1.0);
                cr.arc(
                    content_x + fill_w - r.min(fill_w / 2.0),
                    bar_y + bar_h / 2.0,
                    bar_h * 0.62,
                    0.0,
                    2.0 * std::f64::consts::PI,
                );
                let _ = cr.fill();
            }
        }
    }

    fn sync_live_dial_stitch(&mut self, ctx: &ActionContext) {
        if self.surface == SlotSurface::Dial && self.auto_dial_stitch {
            if let Some(d) = self.slot_dial.or_else(|| parse_dial_slot_idx(ctx.slot)) {
                let cur_ver = dial_stitch_registry().version(&self.device_key);
                if cur_ver != self.seen_dial_ver || self.stitched_dial.is_none() {
                    let (st, ver) = dial_stitch_registry().lookup(&self.device_key, d);
                    self.stitched_dial = st;
                    self.seen_dial_ver = ver;
                    self.sync_pw_lease();
                }
            }
        }
    }
}

impl BallistaAction for MediaAction {
    fn on_load(&mut self, ctx: &mut ActionContext) {
        self.sync_from_settings(ctx);
        self.last_sig.clear();
        self.refresh_snapshot(ctx);
    }

    fn on_key_down(&mut self, ctx: &mut ActionContext) {
        let method = match self.mode_idx {
            0 | 6 => "PlayPause",
            1 => "Play",
            2 => "Pause",
            3 => "Next",
            4 => "Previous",
            5 => "Stop",
            _ => "PlayPause",
        };
        let eff_player = self.effective_player_pref().to_string();
        MprisService::global().invoke_transport(&eff_player, method);
        if matches!(self.mode_idx, 0 | 6) {
            if let Some(ref mut p) = self.cached_player {
                p.status = if p.status == "Playing" {
                    "Paused".to_string()
                } else {
                    "Playing".to_string()
                };
                ctx.mark_dirty();
            }
        }
    }

    fn on_dial_press(&mut self, ctx: &mut ActionContext) {
        self.sync_live_dial_stitch(ctx);
        if let Some(ref st) = self.stitched_dial {
            if st.is_left {
                self.toggle_play_pause(ctx);
            } else {
                self.toggle_stitched_mute(ctx);
            }
            return;
        }
        self.toggle_play_pause(ctx);
    }

    fn on_dial_rotate(&mut self, ctx: &mut ActionContext, delta: i32) {
        if delta == 0 {
            return;
        }
        self.sync_live_dial_stitch(ctx);
        if let Some(ref st) = self.stitched_dial {
            if st.is_left {
                // Left stitched dial (Dial 2): Previous / Next Track with 300ms detent debounce
                let now = Instant::now();
                if let Some(last) = self.last_track_skip {
                    if now.duration_since(last) < Duration::from_millis(300) {
                        return;
                    }
                }
                self.last_track_skip = Some(now);
                self.skip_track(delta > 0, ctx);
            } else {
                // Right stitched dial (Dial 3): Volume Up / Down (MPRIS or PipeWire)
                self.adjust_stitched_volume(delta, ctx);
            }
            return;
        }
        match self.dial_rotate_mode {
            0 => {
                // Default: CCW = Previous Track, CW = Next Track (with 300ms detent debounce so 1 flick skips 1 track!)
                let now = Instant::now();
                if let Some(last) = self.last_track_skip {
                    if now.duration_since(last) < Duration::from_millis(300) {
                        return;
                    }
                }
                self.last_track_skip = Some(now);
                self.skip_track(delta > 0, ctx);
            }
            1 => {
                MprisService::global().adjust_volume(&self.player_pref, delta);
                ctx.mark_dirty();
            }
            _ => {
                // Seek ±5 seconds per step
                let offset_us = (delta as i64) * 5_000_000;
                MprisService::global().seek_offset(&self.player_pref, offset_us);
                if let Some(ref mut p) = self.cached_player {
                    let cur = p.estimated_position_us();
                    p.position_us = if p.length_us > 0 {
                        (cur + offset_us).clamp(0, p.length_us.max(0))
                    } else {
                        (cur + offset_us).max(0)
                    };
                    p.polled_at = Instant::now();
                }
                ctx.mark_dirty();
            }
        }
    }

    fn on_touch_tap(&mut self, ctx: &mut ActionContext, norm_x: f64, _norm_y: f64) {
        self.sync_live_dial_stitch(ctx);
        if let Some(ref st) = self.stitched_dial {
            if st.is_left {
                // Option A clean card: tap Left dial segment to Play / Pause
                self.toggle_play_pause(ctx);
            } else {
                // Tap Right dial segment to toggle Mute & show Volume HUD
                self.toggle_stitched_mute(ctx);
            }
            return;
        }
        // 3 intuitive touch zones matching the [ ⏮ ] [ ⏯ ] [ ⏭ ] controls painted on the 200x100 card!
        if norm_x < 0.33 {
            self.skip_track(false, ctx);
        } else if norm_x > 0.67 {
            self.skip_track(true, ctx);
        } else {
            self.toggle_play_pause(ctx);
        }
    }

    fn tick_interval(&self) -> Option<Duration> {
        if self.surface == SlotSurface::Key
            && self.mode_idx == 6
            && self.auto_grid
            && !self.device_key.is_empty()
            && grid_registry().version(&self.device_key) != self.seen_layout_ver
        {
            return Some(Duration::ZERO);
        }
        let mpris_svc = MprisService::global();
        if mpris_svc.version() != self.last_mpris_ver {
            return Some(Duration::ZERO);
        }
        if self.surface == SlotSurface::Dial && !self.device_key.is_empty() {
            if self.auto_dial_stitch
                && dial_stitch_registry().version(&self.device_key) != self.seen_dial_ver
            {
                return Some(Duration::ZERO);
            }
            if self.stitched_dial.is_some() {
                let hud_on = dial_stitch_registry().is_volume_hud_active(&self.device_key);
                if hud_on
                    || self.was_vol_hud_active
                    || (self.pw_acquired && self.last_pw_ver != self.pw_service.version())
                    || dial_stitch_registry().recently_active(Duration::from_millis(1200))
                    || mpris_svc.recently_updated(Duration::from_millis(1200))
                {
                    return Some(Duration::from_millis(50));
                }
            } else if mpris_svc.recently_updated(Duration::from_millis(1200)) {
                return Some(Duration::from_millis(80));
            }
            // Align Dial steady-state check with host's existing 250ms native tick timer (zero extra
            // wakeups) so D-Bus PropertiesChanged track switches & newly blurred art land in <=250ms!
            return Some(Duration::from_millis(250));
        }
        Some(Duration::from_secs(1))
    }

    fn on_tick(&mut self, ctx: &mut ActionContext) {
        self.refresh_snapshot(ctx);
    }

    fn config_rows(&self, ctx: &ConfigContext) -> Vec<BridgeConfigRow> {
        let players = MprisService::global().list_identities();
        let saved_player = ctx.get_str("player", "Auto (Active Player)");
        let player_sel = players.iter().position(|p| p == &saved_player).unwrap_or(0);

        let status_summary = match &self.cached_player {
            Some(p) => {
                let trk = if p.title.is_empty() {
                    "Idle"
                } else {
                    p.title.as_str()
                };
                if p.length_us > 0 {
                    format!(
                        "{} — {} · {} / {} ({})",
                        p.identity,
                        trk,
                        format_time_us(p.estimated_position_us()),
                        format_time_us(p.length_us),
                        p.status
                    )
                } else {
                    format!("{} — {} ({})", p.identity, trk, p.status)
                }
            }
            None => "No active MPRIS media player detected".to_string(),
        };

        if ctx.surface == SlotSurface::Dial {
            let auto_dial_stitch = ctx.get_bool("auto_dial_stitch", true);
            let grid_cols = ctx
                .available_decks
                .iter()
                .find(|d| d.device_key == ctx.device_key)
                .map(|d| d.grid_cols)
                .unwrap_or(4);
            let (left_d, right_d) = middle_dial_indices(grid_cols);
            let dial_idx_opt = parse_dial_slot_idx(ctx.slot);
            let is_middle_dial = dial_idx_opt
                .map(|d| d == left_d || d == right_d)
                .unwrap_or(false);

            let stitched_d = if auto_dial_stitch && is_middle_dial {
                dial_idx_opt
                    .and_then(|d| dial_stitch_registry().lookup(ctx.device_key, d).0)
                    .or_else(|| self.stitched_dial.clone())
            } else {
                None
            };

            if let Some(ref sd) = stitched_d {
                let mut rows = Vec::new();
                let banner_title = if sd.is_left {
                    format!("Stitched Media Player · Left Dial ({})", sd.master_dial + 1)
                } else {
                    format!("Stitched Media Player · Right Dial ({})", sd.partner_dial + 1)
                };
                let mut banner = make_row(10, "CalloutRow", &banner_title);
                banner.button_icon = "multimedia-player-symbolic".into();
                if sd.is_left {
                    banner.subtitle = format!(
                        "Dial {}: Prev/Next & Play/Pause · Dial {}: Volume & Mute",
                        sd.master_dial + 1,
                        sd.partner_dial + 1
                    );
                } else {
                    banner.subtitle = format!(
                        "Right dial controls Volume & Mute. Configure player, backdrop & volume source on Dial {}.",
                        sd.master_dial + 1
                    );
                    banner.button_label = format!("Select Master Dial ({})", sd.master_dial + 1);
                }
                rows.push(banner);

                let mut r6 = make_row(6, "SwitchRow", "Auto-Stitch Middle Dials");
                r6.subtitle = "Combine the two middle dials into one wide 400×100 Media Player".into();
                r6.active = auto_dial_stitch;
                rows.push(r6);

                if sd.is_left {
                    let mut r1 = make_row(1, "ComboRow", "MPRIS Player");
                    r1.options = players;
                    r1.selected = player_sel;
                    rows.push(r1);

                    let album_bg = ctx.get_bool("stitch_album_backdrop", false);
                    let mut r11 = make_row(11, "SwitchRow", "Album Art Backdrop");
                    r11.subtitle = "Fill the 400×100 card with album artwork instead of Split Cover".into();
                    r11.active = album_bg;
                    rows.push(r11);

                    let mut r20 = make_row(20, "SpinRow", "Background Opacity (%)");
                    r20.subtitle = "0% = transparent over touchstrip wallpaper · 100% = solid card".into();
                    r20.min = 0.0;
                    r20.max = 100.0;
                    r20.step = 5.0;
                    r20.value = ctx.get_f64("stitch_bg_opacity", 100.0).clamp(0.0, 100.0);
                    r20.visible = !album_bg;
                    rows.push(r20);

                    let mut r3 = make_row(3, "SwitchRow", "Show Progress Bar");
                    r3.active = ctx.get_bool("show_progress", true);
                    rows.push(r3);

                    let vol_src = DialVolumeSource::from_str(&ctx.get_str("stitch_volume_source", "auto"));
                    let mut r12 = make_row(12, "ComboRow", "Volume Source (Right Dial)");
                    r12.options = STITCH_VOL_SOURCES.iter().map(|s| s.to_string()).collect();
                    r12.selected = vol_src.index();
                    rows.push(r12);

                    let show_pw = vol_src != DialVolumeSource::Mpris;
                    let pw_kind = TargetKind::from_str(&ctx.get_str("stitch_pw_target_kind", "sink"));
                    let pw_snap = self.pw_service.snapshot_for_volume_control();

                    let mut r13 = make_row(13, "ComboRow", "PipeWire Target Type");
                    r13.options = vec![
                        "Output (Sink)".into(),
                        "Input (Source)".into(),
                        "Application Stream".into(),
                    ];
                    r13.selected = match pw_kind {
                        TargetKind::Sink => 0,
                        TargetKind::Source => 1,
                        TargetKind::App => 2,
                    };
                    r13.visible = show_pw;
                    rows.push(r13);

                    let dev_opts = build_device_options(&pw_snap, pw_kind);
                    let cur_tid = ctx.get_str(
                        "stitch_pw_target_id",
                        if pw_kind == TargetKind::Source {
                            DEFAULT_SOURCE_TOKEN
                        } else {
                            DEFAULT_SINK_TOKEN
                        },
                    );
                    let mut r14 = make_row(14, "ComboRow", "PipeWire Device");
                    r14.options = dev_opts.iter().map(|(_, lbl)| lbl.clone()).collect();
                    r14.selected = dev_opts
                        .iter()
                        .position(|(id, _)| id == &cur_tid)
                        .unwrap_or(0);
                    r14.visible = show_pw && pw_kind != TargetKind::App;
                    rows.push(r14);

                    let app_opts = build_app_options(&pw_snap);
                    let cur_app = ctx.get_str("stitch_pw_app_name", "Spotify");
                    let mut r15 = make_row(15, "ComboRow", "Application");
                    r15.options = app_opts.clone();
                    r15.selected = app_opts
                        .iter()
                        .position(|a| a.eq_ignore_ascii_case(&cur_app))
                        .unwrap_or(app_opts.len().saturating_sub(1));
                    r15.visible = show_pw && pw_kind == TargetKind::App;
                    rows.push(r15);

                    let mut r16 = make_row(16, "EntryRow", "App Process / Name");
                    r16.text = cur_app;
                    r16.visible = show_pw && pw_kind == TargetKind::App;
                    rows.push(r16);

                    let mut r17 = make_row(17, "ButtonRow", "PipeWire Audio Graph");
                    r17.subtitle = format!(
                        "{} output(s), {} input(s), {} stream(s)",
                        pw_snap.sinks.len(),
                        pw_snap.sources.len(),
                        pw_snap.apps.len()
                    );
                    r17.button_label = "Refresh".into();
                    r17.button_icon = "view-refresh-symbolic".into();
                    r17.visible = show_pw;
                    rows.push(r17);

                    let step_pct = ctx.get_usize("stitch_vol_step_pct", 5) as i32;
                    let mut r18 = make_row(18, "ComboRow", "Volume Step Size");
                    r18.options = STITCH_STEP_OPTIONS.iter().map(|s| s.to_string()).collect();
                    r18.selected = STITCH_STEP_VALUES.iter().position(|&v| v == step_pct).unwrap_or(2);
                    rows.push(r18);

                    let max_pct = ctx.get_usize("stitch_vol_max_pct", 100);
                    let mut r19 = make_row(19, "ComboRow", "Max Volume Cap");
                    r19.options = STITCH_MAX_VOL_OPTIONS.iter().map(|s| s.to_string()).collect();
                    r19.selected = if max_pct >= 150 { 1 } else { 0 };
                    r19.visible = show_pw;
                    rows.push(r19);

                    let mut r4 = make_row(4, "ColorRow", "Accent Color");
                    r4.color = ctx.get_str("accent_color", "#9146ff");
                    rows.push(r4);
                }

                let mut r5 = make_row(5, "ActionRow", "Now Playing");
                r5.subtitle = status_summary;
                rows.push(r5);
                return rows;
            }

            // Standalone Single Dial Card Settings
            let mut r0 = make_row(0, "ComboRow", "Dial Rotate");
            r0.options = DIAL_ROTATE_MODES.iter().map(|s| s.to_string()).collect();
            r0.selected = ctx
                .get_usize("dial_rotate_mode", 0)
                .min(r0.options.len() - 1);

            let mut r1 = make_row(1, "ComboRow", "MPRIS Player");
            r1.options = players;
            r1.selected = player_sel;

            let mut r2 = make_row(2, "ComboRow", "Card Layout");
            r2.options = DIAL_CARD_LAYOUTS.iter().map(|s| s.to_string()).collect();
            r2.selected = ctx.get_usize("dial_layout", 0).min(r2.options.len() - 1);

            let mut r3 = make_row(3, "SwitchRow", "Show Progress Bar");
            r3.active = ctx.get_bool("show_progress", true);

            let mut r6 = make_row(6, "SwitchRow", "Auto-Stitch Middle Dials");
            r6.subtitle = format!(
                "Place Media on both Dial {} & Dial {} to combine into a wide player + volume control",
                left_d + 1,
                right_d + 1
            );
            r6.active = auto_dial_stitch;
            r6.visible = is_middle_dial;

            let mut r4 = make_row(4, "ColorRow", "Accent Color");
            r4.color = ctx.get_str("accent_color", "#9146ff");

            let mut r5 = make_row(5, "ActionRow", "Now Playing");
            r5.subtitle = status_summary;

            return vec![r0, r1, r2, r3, r6, r4, r5];
        }

        // Key Mode Settings
        let mode = ctx.get_usize("mode", 0).min(MEDIA_MODES.len() - 1);
        let auto_grid = ctx.get_bool("auto_grid", true);
        let stitched = if mode == 6 && auto_grid {
            parse_key_slot_idx(ctx.slot)
                .and_then(|k| grid_registry().lookup(ctx.device_key, k).0)
                .or_else(|| self.stitched_tile.clone())
        } else {
            None
        };
        let is_stitched = stitched.is_some();
        let is_stitched_member = stitched.as_ref().map(|s| !s.is_master).unwrap_or(false);

        let mut rows = Vec::new();

        if let Some(ref st) = stitched {
            let icon_name = if st.span_cols >= 3 {
                "media-grid-3x3-symbolic"
            } else {
                "media-grid-2x2-symbolic"
            };
            let title = if st.is_master {
                format!("{}×{} Album Art Grid · Master Key", st.span_cols, st.span_rows)
            } else {
                format!("{}×{} Album Art Grid", st.span_cols, st.span_rows)
            };
            let mut banner = make_row(10, "CalloutRow", &title);
            banner.button_icon = icon_name.to_string();
            if st.is_master {
                banner.subtitle = format!(
                    "Top-left master for {} stitched keys · Pure art mode.",
                    st.span_cols * st.span_rows
                );
            } else {
                banner.subtitle = format!(
                    "Tile ({}, {}) · Manage art grid on the master key (Key {}, Top-Left).",
                    st.tile_row + 1,
                    st.tile_col + 1,
                    st.master_key + 1
                );
                banner.button_label = "Select Master Key".to_string();
            }
            rows.push(banner);
        }

        let mut r0 = make_row(0, "ComboRow", "Media Action");
        r0.options = MEDIA_MODES.iter().map(|s| s.to_string()).collect();
        r0.selected = mode;
        rows.push(r0);

        let mut r1 = make_row(1, "ComboRow", "MPRIS Player");
        r1.options = players;
        r1.selected = player_sel;
        r1.visible = !is_stitched_member;
        rows.push(r1);

        let mut r2 = make_row(2, "SwitchRow", "Show Album Art");
        r2.active = ctx.get_bool("show_art", true);
        r2.visible = matches!(mode, 0 | 6) && !is_stitched_member;
        rows.push(r2);

        let mut r5 = make_row(5, "SwitchRow", "Show Track Info");
        r5.active = ctx.get_bool("show_track_info", true);
        r5.subtitle = "Display artist and track name on key".to_string();
        r5.visible = mode == 6 && !is_stitched;
        rows.push(r5);

        let mut r6 = make_row(6, "SwitchRow", "Auto-Stitch Grid");
        r6.active = auto_grid;
        r6.subtitle = "Combine adjacent 2×2 or 3×3 Track Info keys into one cover".to_string();
        r6.visible = mode == 6;
        rows.push(r6);

        let mut r3 = make_row(3, "ColorRow", "Accent Color");
        r3.color = ctx.get_str("accent_color", "#9146ff");
        r3.visible = !is_stitched_member;
        rows.push(r3);

        let mut r4 = make_row(4, "ActionRow", "Live Status");
        r4.subtitle = status_summary;
        rows.push(r4);

        rows
    }

    fn on_button_clicked(&mut self, ctx: &mut ActionContext, row_idx: usize) {
        if ctx.surface == SlotSurface::Key && row_idx == 10 {
            let st = parse_key_slot_idx(ctx.slot)
                .and_then(|k| grid_registry().lookup(ctx.device_key, k).0)
                .or_else(|| self.stitched_tile.clone());
            if let Some(info) = st {
                if !info.is_master {
                    ctx.push(HostCommand::SelectSlot(format!("key_{}", info.master_key)));
                }
            }
        } else if ctx.surface == SlotSurface::Dial {
            if row_idx == 10 {
                let st = parse_dial_slot_idx(ctx.slot)
                    .and_then(|d| dial_stitch_registry().lookup(ctx.device_key, d).0)
                    .or_else(|| self.stitched_dial.clone());
                if let Some(info) = st {
                    if !info.is_left {
                        ctx.push(HostCommand::SelectSlot(format!("dial_{}", info.master_dial)));
                    }
                }
            } else if row_idx == 17 {
                self.pw_service.request_refresh();
                ctx.push(HostCommand::RefreshConfigRows);
                ctx.mark_dirty();
            }
        }
    }

    fn on_config_changed(&mut self, ctx: &mut ActionContext, row_idx: usize, change: ConfigChange) {
        if ctx.surface == SlotSurface::Dial {
            match row_idx {
                0 => {
                    if let Some(sel) = change.selected {
                        ctx.set_setting("dial_rotate_mode", json!(sel));
                    }
                }
                1 => {
                    if let Some(sel) = change.selected {
                        let players = MprisService::global().list_identities();
                        if let Some(name) = players.get(sel) {
                            ctx.set_setting("player", json!(name));
                        }
                    }
                }
                2 => {
                    if let Some(sel) = change.selected {
                        ctx.set_setting("dial_layout", json!(sel));
                    }
                }
                3 => {
                    if let Some(act) = change.active {
                        ctx.set_setting("show_progress", json!(act));
                    }
                }
                4 => {
                    if let Some(col) = change.color {
                        ctx.set_setting("accent_color", json!(col));
                    }
                }
                6 => {
                    if let Some(act) = change.active {
                        ctx.set_setting("auto_dial_stitch", json!(act));
                    }
                }
                11 => {
                    if let Some(act) = change.active {
                        ctx.set_setting("stitch_album_backdrop", json!(act));
                    }
                }
                12 => {
                    if let Some(sel) = change.selected {
                        ctx.set_setting(
                            "stitch_volume_source",
                            json!(DialVolumeSource::from_index(sel).as_str()),
                        );
                    }
                }
                13 => {
                    if let Some(sel) = change.selected {
                        let kind = match sel {
                            1 => TargetKind::Source,
                            2 => TargetKind::App,
                            _ => TargetKind::Sink,
                        };
                        ctx.set_setting("stitch_pw_target_kind", json!(kind.as_str()));
                        match kind {
                            TargetKind::Sink => {
                                ctx.set_setting("stitch_pw_target_id", json!(DEFAULT_SINK_TOKEN));
                            }
                            TargetKind::Source => {
                                ctx.set_setting("stitch_pw_target_id", json!(DEFAULT_SOURCE_TOKEN));
                            }
                            TargetKind::App => {
                                if ctx.get_str("stitch_pw_app_name", "").is_empty() {
                                    ctx.set_setting("stitch_pw_app_name", json!("Spotify"));
                                }
                            }
                        }
                    }
                }
                14 => {
                    if let Some(sel) = change.selected {
                        let pw_snap = self.pw_service.snapshot_for_volume_control();
                        let kind = TargetKind::from_str(&ctx.get_str("stitch_pw_target_kind", "sink"));
                        let opts = build_device_options(&pw_snap, kind);
                        if let Some((id, _)) = opts.get(sel) {
                            ctx.set_setting("stitch_pw_target_id", json!(id));
                        }
                    }
                }
                15 => {
                    if let Some(sel) = change.selected {
                        let pw_snap = self.pw_service.snapshot_for_volume_control();
                        let opts = build_app_options(&pw_snap);
                        if let Some(chosen) = opts.get(sel) {
                            if chosen != "Custom Application..." {
                                ctx.set_setting("stitch_pw_app_name", json!(chosen));
                            }
                        }
                    }
                }
                16 => {
                    if let Some(txt) = change.text {
                        ctx.set_setting("stitch_pw_app_name", json!(txt.trim()));
                    }
                }
                18 => {
                    if let Some(sel) = change.selected {
                        let v = STITCH_STEP_VALUES.get(sel).copied().unwrap_or(5);
                        ctx.set_setting("stitch_vol_step_pct", json!(v));
                    }
                }
                19 => {
                    if let Some(sel) = change.selected {
                        let cap = if sel == 1 { 150 } else { 100 };
                        ctx.set_setting("stitch_vol_max_pct", json!(cap));
                    }
                }
                20 => {
                    if let Some(val) = change.value {
                        ctx.set_setting(
                            "stitch_bg_opacity",
                            json!(val.round().clamp(0.0, 100.0) as u64),
                        );
                    }
                }
                _ => {}
            }
        } else {
            match row_idx {
                0 => {
                    if let Some(sel) = change.selected {
                        ctx.set_setting("mode", json!(sel));
                    }
                }
                1 => {
                    if let Some(sel) = change.selected {
                        let players = MprisService::global().list_identities();
                        if let Some(name) = players.get(sel) {
                            ctx.set_setting("player", json!(name));
                        }
                    }
                }
                2 => {
                    if let Some(act) = change.active {
                        ctx.set_setting("show_art", json!(act));
                    }
                }
                3 => {
                    if let Some(col) = change.color {
                        ctx.set_setting("accent_color", json!(col));
                    }
                }
                5 => {
                    if let Some(act) = change.active {
                        ctx.set_setting("show_track_info", json!(act));
                    }
                }
                6 => {
                    if let Some(act) = change.active {
                        ctx.set_setting("auto_grid", json!(act));
                    }
                }
                _ => {}
            }
        }
        self.sync_from_settings(ctx);
        self.last_sig.clear();
        self.refresh_snapshot(ctx);
        ctx.push(HostCommand::RefreshConfigRows);
        ctx.mark_dirty();
    }

    fn render_visual(&self, cr: &cairo::Context, w: f64, h: f64) -> bool {
        let surface = if w > h * 1.35 {
            SlotSurface::Dial
        } else {
            self.surface
        };
        self.render_visual_for_surface(cr, w, h, surface)
    }

    fn render_visual_for_surface(
        &self,
        cr: &cairo::Context,
        w: f64,
        h: f64,
        surface: SlotSurface,
    ) -> bool {
        if surface == SlotSurface::Dial || w > h * 1.35 {
            let live_stitched = if self.auto_dial_stitch {
                self.slot_dial
                    .and_then(|d| dial_stitch_registry().lookup(&self.device_key, d).0)
                    .or_else(|| self.stitched_dial.clone())
            } else {
                None
            };
            if let Some(ref st) = live_stitched {
                self.render_stitched_dial_card(cr, w, h, st);
            } else {
                self.render_dial_card(cr, w, h);
            }
            return true;
        }

        let (ar, ag, ab) = parse_hex(self.effective_accent_color()).unwrap_or((0.569, 0.275, 1.0));
        let is_playing = self
            .cached_player
            .as_ref()
            .map(|p| p.status == "Playing")
            .unwrap_or(false);

        // Auto-Stitched 2x2 / 3x3 Track Info Grid: pure edge-to-edge album art (zero text, zero scrim)
        if self.mode_idx == 6 {
            let live_tile = if self.auto_grid {
                self.slot_key
                    .and_then(|k| grid_registry().lookup(&self.device_key, k).0)
                    .or_else(|| self.stitched_tile.clone())
            } else {
                None
            };
            if let Some(ref st) = live_tile {
                let grid_w = w * st.span_cols as f64;
                let grid_h = h * st.span_rows as f64;
                let ox = -(st.tile_col as f64) * w;
                let oy = -(st.tile_row as f64) * h;

                let _ = cr.save();
                cr.rectangle(0.0, 0.0, w, h);
                cr.clip();
                cr.translate(ox, oy);

                if st.master_show_art {
                    if let Some(ref art) = self.cached_art {
                        paint_cached_art(cr, art, 0.0, 0.0, grid_w, grid_h, 0.0);
                        let _ = cr.restore();
                        return true;
                    }
                }

                // Cohesive centered vinyl-inspired placeholder spanning the full 2x2 / 3x3 grid when idle or art unavailable
                let gcx = grid_w / 2.0;
                let gcy = grid_h / 2.0;
                let min_gd = grid_w.min(grid_h);
                let disc_r = min_gd * 0.34;
                cr.set_source_rgba(ar, ag, ab, 0.20);
                cr.arc(gcx, gcy, disc_r, 0.0, 2.0 * std::f64::consts::PI);
                let _ = cr.fill();
                cr.set_source_rgba(ar, ag, ab, 0.45);
                cr.set_line_width((min_gd * 0.014).clamp(1.5, 4.0));
                cr.arc(gcx, gcy, disc_r, 0.0, 2.0 * std::f64::consts::PI);
                let _ = cr.stroke();
                cr.set_source_rgba(1.0, 1.0, 1.0, 0.14);
                cr.set_line_width((min_gd * 0.010).clamp(1.0, 2.5));
                cr.arc(gcx, gcy, disc_r * 0.68, 0.0, 2.0 * std::f64::consts::PI);
                let _ = cr.stroke();
                draw_transport_glyph(
                    cr,
                    gcx,
                    gcy,
                    min_gd * 0.12,
                    0,
                    is_playing,
                    (0.94, 0.94, 1.0),
                );
                let _ = cr.restore();
                return true;
            }
        }

        // Square Key Rendering (album art backdrop only when enabled and available)
        let want_art = matches!(self.mode_idx, 0 | 6) && self.show_art_backdrop;
        if want_art {
            if let Some(ref art) = self.cached_art {
                paint_cached_art(cr, art, 0.0, 0.0, w, h, 0.0);
                // Omit dark scrim on 1x1 Track Info when Track Info text is disabled so album art stays pure and bright
                if self.mode_idx == 0 || self.show_track_info {
                    let scrim = cairo::LinearGradient::new(0.0, 0.0, 0.0, h);
                    if self.mode_idx == 6 {
                        scrim.add_color_stop_rgba(0.0, 0.0, 0.0, 0.0, 0.50);
                        scrim.add_color_stop_rgba(0.45, 0.0, 0.0, 0.0, 0.10);
                        scrim.add_color_stop_rgba(1.0, 0.0, 0.0, 0.0, 0.78);
                    } else {
                        scrim.add_color_stop_rgba(0.0, 0.0, 0.0, 0.0, 0.48);
                        scrim.add_color_stop_rgba(1.0, 0.0, 0.0, 0.0, 0.62);
                    }
                    let _ = cr.set_source(&scrim);
                    cr.rectangle(0.0, 0.0, w, h);
                    let _ = cr.fill();
                }
            }
        }

        if self.mode_idx == 6 {
            if !want_art || self.cached_art.is_none() {
                let min_d = w.min(h);
                cr.set_source_rgba(ar, ag, ab, 0.22);
                cr.arc(w / 2.0, h / 2.0, min_d * 0.28, 0.0, 2.0 * std::f64::consts::PI);
                let _ = cr.fill();
                draw_transport_glyph(
                    cr,
                    w / 2.0,
                    h / 2.0,
                    min_d * 0.16,
                    0,
                    is_playing,
                    (0.92, 0.92, 0.98),
                );
            }
            return true;
        }

        // Transport modes (0..=5)
        let min_d = w.min(h).max(24.0);
        let cx = w / 2.0;
        let cy = h / 2.0;
        let badge_r = min_d * 0.30;

        if self.mode_idx == 0 && is_playing {
            cr.set_source_rgba(ar, ag, ab, 0.32);
            cr.arc(cx, cy, badge_r * 1.12, 0.0, 2.0 * std::f64::consts::PI);
            let _ = cr.fill();
            cr.set_source_rgba(ar, ag, ab, 0.95);
            cr.set_line_width((min_d * 0.028).clamp(1.5, 3.0));
            cr.arc(cx, cy, badge_r, 0.0, 2.0 * std::f64::consts::PI);
            let _ = cr.stroke();
        } else {
            cr.set_source_rgba(1.0, 1.0, 1.0, 0.09);
            cr.arc(cx, cy, badge_r, 0.0, 2.0 * std::f64::consts::PI);
            let _ = cr.fill();
        }

        draw_transport_glyph(
            cr,
            cx,
            cy,
            min_d * 0.18,
            self.mode_idx,
            is_playing,
            (0.97, 0.97, 1.0),
        );
        true
    }
}

fn format_time_us(us: i64) -> String {
    let total_secs = (us.max(0) / 1_000_000) as u64;
    let hrs = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hrs > 0 {
        format!("{}:{:02}:{:02}", hrs, mins, secs)
    } else {
        format!("{}:{:02}", mins, secs)
    }
}

fn draw_rounded_rect(cr: &cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    cr.new_sub_path();
    cr.arc(x + w - r, y + r, r, -std::f64::consts::FRAC_PI_2, 0.0);
    cr.arc(x + w - r, y + h - r, r, 0.0, std::f64::consts::FRAC_PI_2);
    cr.arc(x + r, y + h - r, r, std::f64::consts::FRAC_PI_2, std::f64::consts::PI);
    cr.arc(x + r, y + r, r, std::f64::consts::PI, 3.0 * std::f64::consts::FRAC_PI_2);
    cr.close_path();
}

fn draw_transport_glyph(
    cr: &cairo::Context,
    cx: f64,
    cy: f64,
    s: f64,
    mode_idx: usize,
    is_playing: bool,
    rgb: (f64, f64, f64),
) {
    cr.set_source_rgb(rgb.0, rgb.1, rgb.2);
    let draw_pause = mode_idx == 2 || (mode_idx == 0 && is_playing);
    let draw_play = mode_idx == 1 || (mode_idx == 0 && !is_playing);

    if draw_pause {
        let bw = s * 0.42;
        let gap = s * 0.32;
        let bh = s * 1.45;
        cr.rectangle(cx - gap / 2.0 - bw, cy - bh / 2.0, bw, bh);
        cr.rectangle(cx + gap / 2.0, cy - bh / 2.0, bw, bh);
        let _ = cr.fill();
    } else if draw_play {
        let ox = s * 0.14;
        cr.new_path();
        cr.move_to(cx - s * 0.65 + ox, cy - s * 0.80);
        cr.line_to(cx + s * 0.85 + ox, cy);
        cr.line_to(cx - s * 0.65 + ox, cy + s * 0.80);
        cr.close_path();
        let _ = cr.fill();
    } else if mode_idx == 3 {
        cr.new_path();
        cr.move_to(cx - s * 0.82, cy - s * 0.72);
        cr.line_to(cx + s * 0.32, cy);
        cr.line_to(cx - s * 0.82, cy + s * 0.72);
        cr.close_path();
        let _ = cr.fill();
        cr.rectangle(cx + s * 0.42, cy - s * 0.72, s * 0.34, s * 1.44);
        let _ = cr.fill();
    } else if mode_idx == 4 {
        cr.rectangle(cx - s * 0.76, cy - s * 0.72, s * 0.34, s * 1.44);
        let _ = cr.fill();
        cr.new_path();
        cr.move_to(cx + s * 0.82, cy - s * 0.72);
        cr.line_to(cx - s * 0.32, cy);
        cr.line_to(cx + s * 0.82, cy + s * 0.72);
        cr.close_path();
        let _ = cr.fill();
    } else if mode_idx == 5 {
        let sq = s * 1.25;
        cr.rectangle(cx - sq / 2.0, cy - sq / 2.0, sq, sq);
        let _ = cr.fill();
    }
}

fn draw_speaker_glyph(
    cr: &cairo::Context,
    cx: f64,
    cy: f64,
    sz: f64,
    muted: bool,
    rgb: (f64, f64, f64),
) {
    let u = sz / 22.0;
    cr.set_source_rgb(rgb.0, rgb.1, rgb.2);
    draw_rounded_rect(cr, cx - 8.5 * u, cy - 3.6 * u, 4.0 * u, 7.2 * u, 1.0 * u);
    let _ = cr.fill();
    cr.new_path();
    cr.move_to(cx - 4.8 * u, cy - 3.6 * u);
    cr.line_to(cx + 0.8 * u, cy - 7.8 * u);
    cr.line_to(cx + 0.8 * u, cy + 7.8 * u);
    cr.line_to(cx - 4.8 * u, cy + 3.6 * u);
    cr.close_path();
    let _ = cr.fill();

    cr.set_line_cap(cairo::LineCap::Round);
    if !muted {
        cr.set_line_width(1.8 * u);
        cr.new_path();
        cr.arc(cx + 1.0 * u, cy, 4.4 * u, (-50.0f64).to_radians(), 50.0f64.to_radians());
        let _ = cr.stroke();
        cr.new_path();
        cr.arc(cx + 1.0 * u, cy, 7.6 * u, (-42.0f64).to_radians(), 42.0f64.to_radians());
        let _ = cr.stroke();
    } else {
        cr.set_line_width(2.0 * u);
        cr.move_to(cx + 3.2 * u, cy - 3.6 * u);
        cr.line_to(cx + 9.2 * u, cy + 3.6 * u);
        cr.move_to(cx + 9.2 * u, cy - 3.6 * u);
        cr.line_to(cx + 3.2 * u, cy + 3.6 * u);
        let _ = cr.stroke();
    }
}

fn paint_bgra_cover(
    cr: &cairo::Context,
    width: i32,
    height: i32,
    bgra_premul: &[u8],
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    radius: f64,
) {
    let stride = width * 4;
    if width <= 0 || height <= 0 || bgra_premul.len() < (stride * height) as usize {
        return;
    }
    if let Ok(surf) = cairo::ImageSurface::create_for_data(
        bgra_premul.to_vec(),
        cairo::Format::ARgb32,
        width,
        height,
        stride,
    ) {
        let _ = cr.save();
        if radius > 0.0 {
            draw_rounded_rect(cr, x, y, w, h, radius);
            cr.clip();
        } else {
            cr.rectangle(x, y, w, h);
            cr.clip();
        }
        let sx = w / width as f64;
        let sy = h / height as f64;
        let scale = sx.max(sy);
        let dw = width as f64 * scale;
        let dh = height as f64 * scale;
        let ox = x + (w - dw) / 2.0;
        let oy = y + (h - dh) / 2.0;
        cr.translate(ox, oy);
        cr.scale(scale, scale);
        let _ = cr.set_source_surface(&surf, 0.0, 0.0);
        let _ = cr.paint();
        let _ = cr.restore();
    }
}

fn paint_cached_art(
    cr: &cairo::Context,
    art: &CachedArt,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    radius: f64,
) {
    paint_bgra_cover(cr, art.width, art.height, &art.bgra_premul, x, y, w, h, radius);
}

fn paint_cached_art_blurred(
    cr: &cairo::Context,
    art: &CachedArt,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    radius: f64,
) {
    if art.blur_width > 0 && art.blur_height > 0 && !art.blurred_bgra_premul.is_empty() {
        paint_bgra_cover(
            cr,
            art.blur_width,
            art.blur_height,
            &art.blurred_bgra_premul,
            x,
            y,
            w,
            h,
            radius,
        );
    } else {
        paint_cached_art(cr, art, x, y, w, h, radius);
    }
}

fn variant_to_i64(v: &glib::Variant) -> Option<i64> {
    v.get::<i64>()
        .or_else(|| v.get::<u64>().map(|x| x as i64))
        .or_else(|| v.get::<i32>().map(|x| x as i64))
        .or_else(|| v.get::<u32>().map(|x| x as i64))
        .or_else(|| v.get::<f64>().map(|x| x as i64))
}

fn poll_mpris_players(conn: &gio::DBusConnection) -> Vec<MprisPlayerInfo> {
    let Ok(reply) = conn.call_sync(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "ListNames",
        None,
        Some(VariantTy::new("(as)").unwrap()),
        gio::DBusCallFlags::NONE,
        1000,
        gio::Cancellable::NONE,
    ) else {
        return Vec::new();
    };

    let mut players = Vec::new();
    let names_var = reply.child_value(0);
    for i in 0..names_var.n_children() {
        let Some(bus_name) = names_var.child_value(i).str().map(|s| s.to_string()) else {
            continue;
        };
        if !bus_name.starts_with("org.mpris.MediaPlayer2.") {
            continue;
        }

        let mut info = MprisPlayerInfo {
            bus_name: bus_name.clone(),
            identity: bus_name
                .trim_start_matches("org.mpris.MediaPlayer2.")
                .split('.')
                .next()
                .unwrap_or("Player")
                .to_string(),
            status: "Stopped".to_string(),
            volume: 1.0,
            rate: 1.0,
            polled_at: Instant::now(),
            ..Default::default()
        };

        // Read Identity
        if let Ok(id_rep) = conn.call_sync(
            Some(&bus_name),
            "/org/mpris/MediaPlayer2",
            "org.freedesktop.DBus.Properties",
            "Get",
            Some(&("org.mpris.MediaPlayer2", "Identity").to_variant()),
            Some(VariantTy::new("(v)").unwrap()),
            gio::DBusCallFlags::NONE,
            500,
            gio::Cancellable::NONE,
        ) {
            if let Some(id_str) = id_rep
                .child_value(0)
                .as_variant()
                .and_then(|v| v.str().map(|s| s.to_string()))
            {
                if !id_str.is_empty() {
                    info.identity = id_str;
                }
            }
        }

        // Read Player Properties (PlaybackStatus, Metadata, Volume, Rate, Position)
        if let Ok(props_rep) = conn.call_sync(
            Some(&bus_name),
            "/org/mpris/MediaPlayer2",
            "org.freedesktop.DBus.Properties",
            "GetAll",
            Some(&("org.mpris.MediaPlayer2.Player",).to_variant()),
            Some(VariantTy::new("(a{sv})").unwrap()),
            gio::DBusCallFlags::NONE,
            600,
            gio::Cancellable::NONE,
        ) {
            let dict = props_rep.child_value(0);
            for j in 0..dict.n_children() {
                let entry = dict.child_value(j);
                let key = entry.child_value(0).str().unwrap_or("").to_string();
                let Some(val) = entry.child_value(1).as_variant() else {
                    continue;
                };
                match key.as_str() {
                    "PlaybackStatus" => {
                        if let Some(s) = val.str() {
                            info.status = s.to_string();
                        }
                    }
                    "Volume" => {
                        if let Some(v) = val.get::<f64>() {
                            info.volume = v.clamp(0.0, 1.5);
                            info.has_volume = true;
                        }
                    }
                    "Rate" => {
                        if let Some(r) = val.get::<f64>() {
                            if r > 0.0 {
                                info.rate = r;
                            }
                        }
                    }
                    "Position" => {
                        if let Some(p) = variant_to_i64(&val) {
                            info.position_us = p.max(0);
                        }
                    }
                    "Metadata" => {
                        for k in 0..val.n_children() {
                            let m_entry = val.child_value(k);
                            let mk = m_entry.child_value(0).str().unwrap_or("").to_string();
                            let Some(mv) = m_entry.child_value(1).as_variant() else {
                                continue;
                            };
                            match mk.as_str() {
                                "xesam:title" => {
                                    if let Some(s) = mv.str() {
                                        info.title = s.to_string();
                                    }
                                }
                                "xesam:album" => {
                                    if let Some(s) = mv.str() {
                                        info.album = s.to_string();
                                    }
                                }
                                "mpris:artUrl" => {
                                    if let Some(s) = mv.str() {
                                        info.art_url = s.to_string();
                                    }
                                }
                                "mpris:length" => {
                                    if let Some(len) = variant_to_i64(&mv) {
                                        info.length_us = len.max(0);
                                    }
                                }
                                "xesam:artist" => {
                                    if let Some(s) = mv.str() {
                                        info.artist = s.to_string();
                                    } else if mv.n_children() > 0 {
                                        let mut artists = Vec::new();
                                        for a in 0..mv.n_children() {
                                            if let Some(s) = mv.child_value(a).str() {
                                                if !s.is_empty() {
                                                    artists.push(s.to_string());
                                                }
                                            }
                                        }
                                        info.artist = artists.join(", ");
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        // Explicitly query `Position` per MPRIS2 spec (Spotify, Chromium, Music Assistant often require Properties.Get)
        if let Ok(pos_rep) = conn.call_sync(
            Some(&bus_name),
            "/org/mpris/MediaPlayer2",
            "org.freedesktop.DBus.Properties",
            "Get",
            Some(&("org.mpris.MediaPlayer2.Player", "Position").to_variant()),
            Some(VariantTy::new("(v)").unwrap()),
            gio::DBusCallFlags::NONE,
            400,
            gio::Cancellable::NONE,
        ) {
            if let Some(val) = pos_rep.child_value(0).as_variant() {
                if let Some(p) = variant_to_i64(&val) {
                    info.position_us = p.max(0);
                    info.polled_at = Instant::now();
                }
            }
        }

        players.push(info);
    }

    players
}

fn call_mpris_method(bus_name: &str, method: &str) {
    if let Ok(conn) = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE) {
        let _ = conn.call_sync(
            Some(bus_name),
            "/org/mpris/MediaPlayer2",
            "org.mpris.MediaPlayer2.Player",
            method,
            None,
            None,
            gio::DBusCallFlags::NONE,
            1000,
            gio::Cancellable::NONE,
        );
    }
}

fn call_mpris_seek(bus_name: &str, offset_us: i64) {
    if let Ok(conn) = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE) {
        let _ = conn.call_sync(
            Some(bus_name),
            "/org/mpris/MediaPlayer2",
            "org.mpris.MediaPlayer2.Player",
            "Seek",
            Some(&(offset_us,).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            1000,
            gio::Cancellable::NONE,
        );
    }
}

fn set_mpris_volume(bus_name: &str, vol: f64) {
    if let Ok(conn) = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE) {
        let val = vol.to_variant();
        let _ = conn.call_sync(
            Some(bus_name),
            "/org/mpris/MediaPlayer2",
            "org.freedesktop.DBus.Properties",
            "Set",
            Some(&("org.mpris.MediaPlayer2.Player", "Volume", val).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            1000,
            gio::Cancellable::NONE,
        );
    }
}

fn prune_album_art_cache(dir: &std::path::Path, max_entries: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) == Some("img") {
                let mtime = e
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .unwrap_or(std::time::UNIX_EPOCH);
                Some((mtime, p))
            } else {
                None
            }
        })
        .collect();
    if files.len() <= max_entries {
        return;
    }
    files.sort_by_key(|(mtime, _)| *mtime);
    let to_delete = files.len().saturating_sub(max_entries);
    for (_, path) in files.into_iter().take(to_delete) {
        let _ = std::fs::remove_file(path);
    }
}

/// Fetches album art from `file://`, `http://` (e.g. local Music Assistant), or `https://`
/// and decodes it to a crisp 480x480 premultiplied BGRA32 buffer (supersampled for 1x1, 2x2, and 3x3 key grids).
fn fetch_and_decode_art(url: &str) -> Option<CachedArt> {
    let bytes: Vec<u8> = if let Some(path_raw) = url.strip_prefix("file://") {
        let decoded_path = percent_decode(path_raw);
        std::fs::read(decoded_path).ok()?
    } else if url.starts_with("http://") || url.starts_with("https://") {
        let cache_dir = glib::user_cache_dir().join("ballista").join("album_art");
        let _ = std::fs::create_dir_all(&cache_dir);
        let hash = fnv1a_hash(url);
        let cache_file: PathBuf = cache_dir.join(format!("{hash:016x}.img"));
        if cache_file.exists() {
            std::fs::read(&cache_file).ok()?
        } else {
            let out = std::process::Command::new("curl")
                .args(["-sSL", "--connect-timeout", "2", "--max-time", "4", "--fail", url])
                .output()
                .ok()?;
            if !out.status.success() || out.stdout.is_empty() {
                return None;
            }
            let _ = std::fs::write(&cache_file, &out.stdout);
            prune_album_art_cache(&cache_dir, 96);
            out.stdout
        }
    } else if std::path::Path::new(url).exists() {
        std::fs::read(url).ok()?
    } else {
        return None;
    };

    let dyn_img = image::load_from_memory(&bytes).ok()?;
    let resized = dyn_img.resize_to_fill(480, 480, image::imageops::FilterType::Lanczos3);
    let rgba = resized.to_rgba8();
    let (w, h) = rgba.dimensions();
    let rgba_to_premul_bgra = |img: &image::RgbaImage| -> Vec<u8> {
        let (iw, ih) = img.dimensions();
        let mut out = Vec::with_capacity((iw * ih * 4) as usize);
        for px in img.pixels() {
            let a = px[3] as u32;
            let r = (px[0] as u32 * a / 255) as u8;
            let g = (px[1] as u32 * a / 255) as u8;
            let b = (px[2] as u32 * a / 255) as u8;
            out.push(b);
            out.push(g);
            out.push(r);
            out.push(px[3]);
        }
        out
    };
    let bgra = rgba_to_premul_bgra(&rgba);

    // Pre-compute a lush Gaussian-blurred copy once at decode time (zero per-frame blur cost!)
    let small = resized.resize_to_fill(128, 128, image::imageops::FilterType::Triangle);
    let blurred_rgba = image::imageops::blur(&small.to_rgba8(), 5.0);
    let (bw, bh) = blurred_rgba.dimensions();
    let blurred_bgra = rgba_to_premul_bgra(&blurred_rgba);

    Some(CachedArt {
        width: w as i32,
        height: h as i32,
        bgra_premul: bgra,
        blur_width: bw as i32,
        blur_height: bh as i32,
        blurred_bgra_premul: blurred_bgra,
    })
}

fn fnv1a_hash(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex_str, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_sdk::plugin::DeckDeviceInfo;

    fn make_deck(key: &str, rows: usize, cols: usize) -> Vec<DeckDeviceInfo> {
        vec![DeckDeviceInfo {
            device_key: key.to_string(),
            display_name: "Test Deck".to_string(),
            page_names: vec!["Page 1".to_string()],
            has_touchscreen: false,
            grid_rows: rows,
            grid_cols: cols,
        }]
    }

    fn load_track_info(
        act: &mut MediaAction,
        dkey: &str,
        slot: &str,
        decks: &[DeckDeviceInfo],
        settings: &mut HashMap<String, serde_json::Value>,
    ) -> Vec<HostCommand> {
        let profiles = vec!["Default".to_string()];
        let mut ctx = ActionContext::with_decks(
            slot,
            settings,
            &profiles,
            "Default",
            0,
            1,
            80,
            dkey,
            decks,
        );
        act.on_load(&mut ctx);
        ctx.commands
    }

    #[test]
    fn track_info_1x1_emits_and_toggles_labels_cleanly() {
        let dkey = "test_media_1x1_labels";
        let decks = make_deck(dkey, 3, 5);
        let profiles = vec!["Default".to_string()];
        let mut settings = HashMap::new();
        settings.insert("mode".into(), json!(6));

        let mut act = MediaAction::new();
        let cmds = load_track_info(&mut act, dkey, "key_0", &decks, &mut settings);

        // Default show_track_info=true emits Top & Bottom SetLabel commands
        let has_top = cmds.iter().any(|c| matches!(c, HostCommand::SetLabel { position: LabelPos::Top, .. }));
        let has_bot = cmds.iter().any(|c| matches!(c, HostCommand::SetLabel { position: LabelPos::Bottom, text, .. } if !text.is_empty()));
        assert!(has_top, "Track Info should emit Top label when show_track_info is enabled");
        assert!(has_bot, "Track Info should emit non-empty Bottom label when show_track_info is enabled");

        // Disabling Show Track Info (row 5) clears both Top and Bottom labels
        let mut ctx = ActionContext::with_decks("key_0", &mut settings, &profiles, "Default", 0, 1, 80, dkey, &decks);
        act.on_config_changed(&mut ctx, 5, ConfigChange { active: Some(false), ..Default::default() });
        let cleared_top = ctx.commands.iter().any(|c| matches!(c, HostCommand::SetLabel { position: LabelPos::Top, text, .. } if text.is_empty()));
        let cleared_bot = ctx.commands.iter().any(|c| matches!(c, HostCommand::SetLabel { position: LabelPos::Bottom, text, .. } if text.is_empty()));
        assert!(cleared_top && cleared_bot, "Disabling Show Track Info must clear Top and Bottom labels");
        assert!(!act.show_track_info);
    }

    #[test]
    fn auto_stitch_detects_2x2_grid_inherits_master_settings_and_jumps_to_master() {
        let dkey = "test_media_auto_2x2";
        let decks = make_deck(dkey, 2, 4); // Stream Deck + (2x4)
        let profiles = vec!["Default".to_string()];

        // Place 2x2 block at cols 1..=2, rows 0..=1 -> keys 1 (master), 2, 5, 6
        let mut s1 = HashMap::from([
            ("mode".into(), json!(6)),
            ("player".into(), json!("Spotify")),
            ("accent_color".into(), json!("#1db954")),
        ]);
        let mut s2 = HashMap::from([("mode".into(), json!(6))]);
        let mut s5 = HashMap::from([("mode".into(), json!(6))]);
        let mut s6 = HashMap::from([("mode".into(), json!(6))]);

        let mut a1 = MediaAction::new();
        let mut a2 = MediaAction::new();
        let mut a5 = MediaAction::new();
        let mut a6 = MediaAction::new();

        load_track_info(&mut a1, dkey, "key_1", &decks, &mut s1);
        load_track_info(&mut a2, dkey, "key_2", &decks, &mut s2);
        load_track_info(&mut a5, dkey, "key_5", &decks, &mut s5);
        // Only 3 keys so far -> must stay unstitched (1x1)
        assert!(a5.stitched_tile.is_none());

        // 4th key completes the 2x2 square -> stitches immediately!
        let cmds6 = load_track_info(&mut a6, dkey, "key_6", &decks, &mut s6);
        let st6 = a6.stitched_tile.as_ref().expect("Bottom-right key 6 must stitch into 2x2");
        assert_eq!(st6.master_key, 1);
        assert_eq!((st6.tile_col, st6.tile_row), (1, 1));
        assert_eq!((st6.span_cols, st6.span_rows), (2, 2));
        assert!(!st6.is_master);
        assert_eq!(st6.master_player_pref, "Spotify");
        assert_eq!(st6.master_accent_color, "#1db954");
        // Pure art mode clears labels on stitched tiles
        assert!(cmds6.iter().any(|c| matches!(c, HostCommand::SetLabel { position: LabelPos::Bottom, text, .. } if text.is_empty())));

        // Earlier sibling (master a1) sees bumped layout version -> immediate tick_interval(ZERO)
        assert_eq!(a1.tick_interval(), Some(Duration::ZERO));
        {
            let mut ctx1 = ActionContext::with_decks("key_1", &mut s1, &profiles, "Default", 0, 1, 80, dkey, &decks);
            a1.on_tick(&mut ctx1);
        }
        let st1 = a1.stitched_tile.as_ref().expect("Master key 1 must stitch on tick");
        assert!(st1.is_master);
        assert_eq!((st1.tile_col, st1.tile_row), (0, 0));

        // Member inspector shows CalloutRow with 2x2 symbolic icon + Select Master Key button and hides player/art/accent
        let cfg6 = ConfigContext {
            slot: "key_6",
            surface: SlotSurface::Key,
            settings: &s6,
            available_profiles: &profiles,
            active_profile_name: "Default",
            current_page_idx: 0,
            total_pages: 1,
            current_brightness: 80,
            device_key: dkey,
            available_decks: &decks,
        };
        let rows6 = a6.config_rows(&cfg6);
        let banner6 = rows6.iter().find(|r| r.row_type == "CalloutRow").expect("Member must have CalloutRow");
        assert_eq!(banner6.button_icon, "media-grid-2x2-symbolic");
        assert_eq!(banner6.button_label, "Select Master Key");
        assert!(banner6.subtitle.contains("master key (Key 2, Top-Left)"));
        assert!(!rows6.iter().find(|r| r.index == 1).unwrap().visible); // MPRIS Player hidden on member
        assert!(!rows6.iter().find(|r| r.index == 5).unwrap().visible); // Show Track Info hidden when stitched

        // Clicking Select Master Key (row 10) jumps directly to key_1
        let mut ctx6_btn = ActionContext::with_decks("key_6", &mut s6, &profiles, "Default", 0, 1, 80, dkey, &decks);
        a6.on_button_clicked(&mut ctx6_btn, 10);
        assert!(ctx6_btn.commands.iter().any(|c| matches!(c, HostCommand::SelectSlot(s) if s == "key_1")));

        // Master inspector shows Master Key CalloutRow without jump button and exposes MPRIS Player
        let cfg1 = ConfigContext {
            slot: "key_1",
            surface: SlotSurface::Key,
            settings: &s1,
            available_profiles: &profiles,
            active_profile_name: "Default",
            current_page_idx: 0,
            total_pages: 1,
            current_brightness: 80,
            device_key: dkey,
            available_decks: &decks,
        };
        let rows1 = a1.config_rows(&cfg1);
        let banner1 = rows1.iter().find(|r| r.row_type == "CalloutRow").expect("Master must have CalloutRow");
        assert_eq!(banner1.button_icon, "media-grid-2x2-symbolic");
        assert!(banner1.title.contains("Master Key"));
        assert!(banner1.button_label.is_empty());
        assert!(rows1.iter().find(|r| r.index == 1).unwrap().visible); // MPRIS Player visible on master

        // Dropping bottom-right key un-stitches remaining siblings cleanly
        drop(a6);
        assert_eq!(a1.tick_interval(), Some(Duration::ZERO));
        let mut ctx1_after = ActionContext::with_decks("key_1", &mut s1, &profiles, "Default", 0, 1, 80, dkey, &decks);
        a1.on_tick(&mut ctx1_after);
        assert!(a1.stitched_tile.is_none());
    }

    #[test]
    fn auto_stitch_detects_3x3_grid_and_preserves_instance_on_slot_replacement() {
        let dkey = "test_media_auto_3x3";
        let decks = make_deck(dkey, 4, 8); // Stream Deck XL (4x8)
        let profiles = vec!["Default".to_string()];

        // 3x3 block at rows 0..=2, cols 2..=4
        let mut actions = Vec::new();
        let mut settings_list = Vec::new();
        for r in 0..3 {
            for c in 2..5 {
                let k = r * 8 + c;
                let mut s = HashMap::from([("mode".into(), json!(6))]);
                let mut a = MediaAction::new();
                load_track_info(&mut a, dkey, &format!("key_{k}"), &decks, &mut s);
                actions.push((k, a));
                settings_list.push(s);
            }
        }

        // Last tile (row 2, col 4 -> key 20) should stitch as 3x3 with master key 2
        let (last_k, ref last_a) = actions[8];
        assert_eq!(last_k, 20);
        let st = last_a.stitched_tile.as_ref().expect("9th key must stitch into 3x3");
        assert_eq!(st.master_key, 2);
        assert_eq!((st.tile_col, st.tile_row), (2, 2));
        assert_eq!((st.span_cols, st.span_rows), (3, 3));

        let cfg = ConfigContext {
            slot: "key_20",
            surface: SlotSurface::Key,
            settings: &settings_list[8],
            available_profiles: &profiles,
            active_profile_name: "Default",
            current_page_idx: 0,
            total_pages: 1,
            current_brightness: 80,
            device_key: dkey,
            available_decks: &decks,
        };
        let rows = last_a.config_rows(&cfg);
        let banner = rows.iter().find(|r| r.row_type == "CalloutRow").unwrap();
        assert_eq!(banner.button_icon, "media-grid-3x3-symbolic");

        // Simulate sync_page slot replacement: load a NEW instance at key_2 BEFORE dropping OLD key_2
        let mut replacement_settings = HashMap::from([("mode".into(), json!(6))]);
        let mut replacement = MediaAction::new();
        load_track_info(&mut replacement, dkey, "key_2", &decks, &mut replacement_settings);
        let old_master = actions.remove(0);
        drop(old_master); // Must NOT unregister `replacement` thanks to instance_id guard!

        let (still_stitched, _) = grid_registry().lookup(dkey, 20);
        assert!(still_stitched.is_some(), "Dropping replaced slot must not unregister new instance");
    }

    #[test]
    fn middle_dials_auto_stitch_with_default_split_cover_and_custom_volume_source() {
        let dkey = "TEST_SDPLUS_MEDIA_STITCH";
        let decks = vec![DeckDeviceInfo {
            device_key: dkey.into(),
            display_name: "Stream Deck +".into(),
            page_names: vec!["Page 1".into()],
            has_touchscreen: true,
            grid_rows: 2,
            grid_cols: 4,
        }];
        let profiles = vec!["Default".to_string()];

        let mut s_left = HashMap::new();
        let mut s_right = HashMap::new();
        let mut d_left = MediaAction::new();
        let mut d_right = MediaAction::new();

        {
            let mut ctx = ActionContext::with_decks("dial_1", &mut s_left, &profiles, "Default", 0, 1, 80, dkey, &decks);
            ctx.surface = SlotSurface::Dial;
            d_left.on_load(&mut ctx);
        }
        // Only Dial 2 present -> not stitched yet
        assert!(d_left.stitched_dial.is_none());

        // Add Dial 3 -> both middle dials auto-stitch!
        {
            let mut ctx = ActionContext::with_decks("dial_2", &mut s_right, &profiles, "Default", 0, 1, 80, dkey, &decks);
            ctx.surface = SlotSurface::Dial;
            d_right.on_load(&mut ctx);
        }
        let st_r = d_right.stitched_dial.as_ref().expect("Dial 3 must stitch with Dial 2");
        assert!(!st_r.is_left && st_r.master_dial == 1 && st_r.partner_dial == 2);
        // Album Art Backdrop is disabled by default!
        assert!(!st_r.master_config.album_backdrop);
        assert_eq!(st_r.master_config.volume_source, DialVolumeSource::Auto);

        // Master Dial 2 refreshes on tick and exposes Album Art Backdrop (OFF) + Volume Source (MPRIS & PipeWire)
        {
            let mut ctx = ActionContext::with_decks("dial_1", &mut s_left, &profiles, "Default", 0, 1, 80, dkey, &decks);
            ctx.surface = SlotSurface::Dial;
            d_left.on_tick(&mut ctx);
        }
        let st_l = d_left.stitched_dial.as_ref().expect("Dial 2 must stitch as master");
        assert!(st_l.is_left);

        let cfg_left = ConfigContext {
            slot: "dial_1",
            surface: SlotSurface::Dial,
            settings: &s_left,
            available_profiles: &profiles,
            active_profile_name: "Default",
            current_page_idx: 0,
            total_pages: 1,
            current_brightness: 80,
            device_key: dkey,
            available_decks: &decks,
        };
        let rows_left = d_left.config_rows(&cfg_left);
        let backdrop_row = rows_left.iter().find(|r| r.index == 11).expect("Album Art Backdrop row");
        assert!(!backdrop_row.active, "Album Art Backdrop must default to OFF");
        let vol_src_row = rows_left.iter().find(|r| r.index == 12).expect("Volume Source row");
        assert_eq!(vol_src_row.options.len(), 3);
        assert!(vol_src_row.options.iter().any(|o| o.contains("MPRIS")));
        assert!(vol_src_row.options.iter().any(|o| o.contains("PipeWire")));

        // Partner Dial 3 clicking its callout button selects Master Dial 2 ("dial_1")
        {
            let mut ctx = ActionContext::with_decks("dial_2", &mut s_right, &profiles, "Default", 0, 1, 80, dkey, &decks);
            ctx.surface = SlotSurface::Dial;
            d_right.on_button_clicked(&mut ctx, 10);
            assert!(ctx.commands.iter().any(|c| matches!(c, HostCommand::SelectSlot(s) if s == "dial_1")));
        }

        // Render both stitched halves (Split Cover at 0% bg_opacity -> transparent corners, plus Full Art Backdrop)
        {
            let mut ctx = ActionContext::with_decks("dial_1", &mut s_left, &profiles, "Default", 0, 1, 80, dkey, &decks);
            ctx.surface = SlotSurface::Dial;
            d_left.on_config_changed(&mut ctx, 20, ConfigChange { value: Some(0.0), ..Default::default() });
        }
        {
            let mut ctx = ActionContext::with_decks("dial_2", &mut s_right, &profiles, "Default", 0, 1, 80, dkey, &decks);
            ctx.surface = SlotSurface::Dial;
            d_right.on_tick(&mut ctx);
        }
        let mut surf_l = cairo::ImageSurface::create(cairo::Format::ARgb32, 200, 100).unwrap();
        {
            let cr = cairo::Context::new(&surf_l).unwrap();
            assert!(d_left.render_visual_for_surface(&cr, 200.0, 100.0, SlotSurface::Dial));
        }
        let data_l = surf_l.data().unwrap();
        assert_eq!(data_l[3], 0, "Stitched Media left corner must be transparent at 0% opacity");

        // Enable Album Art Backdrop and render right half cleanly
        {
            let mut ctx = ActionContext::with_decks("dial_1", &mut s_left, &profiles, "Default", 0, 1, 80, dkey, &decks);
            ctx.surface = SlotSurface::Dial;
            d_left.on_config_changed(&mut ctx, 11, ConfigChange { active: Some(true), ..Default::default() });
        }
        {
            let mut ctx = ActionContext::with_decks("dial_2", &mut s_right, &profiles, "Default", 0, 1, 80, dkey, &decks);
            ctx.surface = SlotSurface::Dial;
            d_right.on_tick(&mut ctx);
        }
        let surf_r = cairo::ImageSurface::create(cairo::Format::ARgb32, 200, 100).unwrap();
        let cr_r = cairo::Context::new(&surf_r).unwrap();
        assert!(d_right.render_visual_for_surface(&cr_r, 200.0, 100.0, SlotSurface::Dial));

        // Twisting right dial arms the 3-second TouchPulse-style Volume HUD and renders cleanly on both halves
        assert!(!dial_stitch_registry().is_volume_hud_active(dkey));
        {
            let mut ctx = ActionContext::with_decks("dial_2", &mut s_right, &profiles, "Default", 0, 1, 80, dkey, &decks);
            ctx.surface = SlotSurface::Dial;
            d_right.on_dial_rotate(&mut ctx, 1);
        }
        assert!(dial_stitch_registry().is_volume_hud_active(dkey), "Rotating right dial must arm 3s Volume HUD");
        let surf_hud_l = cairo::ImageSurface::create(cairo::Format::ARgb32, 200, 100).unwrap();
        let cr_hl = cairo::Context::new(&surf_hud_l).unwrap();
        assert!(d_left.render_visual_for_surface(&cr_hl, 200.0, 100.0, SlotSurface::Dial));
        let surf_hud_r = cairo::ImageSurface::create(cairo::Format::ARgb32, 200, 100).unwrap();
        let cr_hr = cairo::Context::new(&surf_hud_r).unwrap();
        assert!(d_right.render_visual_for_surface(&cr_hr, 200.0, 100.0, SlotSurface::Dial));

        // Disabling Auto-Stitch un-stitches both cleanly
        {
            let mut ctx = ActionContext::with_decks("dial_2", &mut s_right, &profiles, "Default", 0, 1, 80, dkey, &decks);
            ctx.surface = SlotSurface::Dial;
            d_right.on_config_changed(&mut ctx, 6, ConfigChange { active: Some(false), ..Default::default() });
        }
        assert!(d_right.stitched_dial.is_none());
        let (st_left_after, _) = dial_stitch_registry().lookup(dkey, 1);
        assert!(st_left_after.is_none());
    }
}
