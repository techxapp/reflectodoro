//! P2P LAN device pairing + manual delta sync. Backs Settings' "Paired
//! devices" list and "Import from device" dropdown+Sync button -- see
//! docs/dev/p2p-sync.md's "P2P LAN sync" section for the full feature design. This
//! module is the wire-level mechanics: LAN discovery, the pairing handshake,
//! and the sync session itself.
//!
//! ## Security model
//!
//! Pairing is PIN-based, but the PIN is never key material -- it only
//! authenticates a SPAKE2 password-authenticated key exchange (`spake2`
//! crate), which derives a full ~256-bit shared key. That key, not the PIN
//! or any hash of it, is what encrypts every session afterward (`snow`,
//! Noise `NNpsk0`). This matters because a naive "hash the PIN, use it as a
//! key" design would let anyone who merely *records* the pairing handshake
//! brute-force a 6-digit PIN offline in seconds; SPAKE2's guarantee is that
//! a passive eavesdropper learns nothing usable that way -- every PIN guess
//! requires actively interacting with one of the two real devices in real
//! time. The one residual attack (someone on the LAN guessing PINs live
//! against an open pairing window) is closed by `MAX_PAIRING_ATTEMPTS` +
//! `PAIRING_WINDOW` below: a handful of guesses, then the session must be
//! reopened.
//!
//! The Noise handshake immediately after SPAKE2 also doubles as *key
//! confirmation*: if the PIN typed on the joining device didn't match the
//! host's, the two sides derive different SPAKE2 keys, and the Noise
//! handshake's AEAD authentication fails outright rather than silently
//! producing garbage -- that failure is what `handle_pairing_responder`
//! below reports as "PIN mismatch".
//!
//! ## Wire protocol
//!
//! One TCP connection per pairing attempt or sync session, to `PORT` on the
//! peer's LAN address (found via mDNS/Bonjour -- `mdns-sd` on desktop,
//! `NsdManager` via `android_bridge.rs` on Android, `NetService` via
//! `ios_bridge.rs` on iOS). Every message is framed with a
//! `write_frame`/`read_frame` u32-be length prefix.
//!
//! - **Pairing** (dialer writes tag `TAG_PAIRING` first): a raw (unencrypted
//!   -- SPAKE2 messages are safe to send in the clear, that's the whole
//!   point of the protocol) SPAKE2 message exchange, then a Noise `NNpsk0`
//!   handshake keyed by the derived key, then one JSON frame each way
//!   (`PeerIdentity`) over the now-encrypted channel.
//! - **Sync** (dialer writes tag `TAG_SYNC`, then its own device id so the
//!   responder knows which stored `shared_key` to use): a Noise `NNpsk0`
//!   handshake keyed by that peer's stored key, then one JSON frame each way
//!   (`SyncPayload`) carrying delta rows for the six synced tables --
//!   `app_setting` is never included, by design (see docs/dev/p2p-sync.md). Both sides
//!   apply the payload they receive via `import.rs`'s existing merge
//!   functions, always in `ImportMode::Merge`.
//!
//! ## Verified live on one real device pair
//!
//! Pairing and bidirectional sync both completed successfully between a
//! Windows desktop and an Android phone on the same wifi network. That
//! testing is also what surfaced (and got fixes for) several bugs no unit
//! test would have caught: `run_listener` binding only IPv4 while a peer's
//! mDNS resolution could come back with a public IPv6 address instead
//! (fixed by binding both families); two separate cold-start races where
//! `advertise_self` read `device_id`/`device_name` before the database or
//! the frontend's `ensureDeviceName()` had populated them (see
//! `get_or_create_device_id_after_db_ready` and `resync_advertised_name`);
//! and `SyncResult` only ever reporting rows *received*, so a sync that
//! only moved data outward read as "0 rows" even though it worked. Not yet
//! verified: macOS/Linux as either side of a pair, or more than two
//! devices.

use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, SecondsFormat, Utc};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use snow::params::NoiseParams;
use spake2::{Ed25519Group, Identity, Password, Spake2};
use tauri::{AppHandle, Emitter, Manager};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::db;
use crate::import;

#[cfg(not(any(target_os = "android", target_os = "ios")))]
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};

/// TCP port every platform listens on for both pairing and sync connections
/// (disambiguated by the first byte sent -- see `TAG_PAIRING`/`TAG_SYNC`).
/// Arbitrary, chosen to avoid well-known-port collisions.
const PORT: u16 = 47811;
const SERVICE_TYPE: &str = "_reflectodoro._tcp.local.";

const TAG_PAIRING: u8 = 0x01;
const TAG_SYNC: u8 = 0x02;

const MAX_PAIRING_ATTEMPTS: u32 = 5;
const PAIRING_WINDOW: Duration = Duration::from_secs(60);
/// How long a single mDNS browse waits for responses before giving up --
/// applies to both the pairing-candidate list and the "who's online right
/// now" check behind the "Import from device" dropdown.
const BROWSE_WINDOW: Duration = Duration::from_secs(3);

/// Noise's own hard per-message ceiling (protocol-defined, not tunable) --
/// every `read_frame` call site bounds its max length by this (plus a little
/// headroom for Noise's own overhead), which is what actually stops a
/// misbehaving peer from making this device allocate an unbounded buffer
/// from a forged length prefix.
const NOISE_MAX_MSG: usize = 65535;
/// Plaintext chunk size for `send_encrypted_json`/`recv_encrypted_json` --
/// comfortably under `NOISE_MAX_MSG` once Noise's ~16-byte AEAD tag and this
/// module's own framing are accounted for.
const PLAINTEXT_CHUNK: usize = 60_000;

fn noise_params() -> NoiseParams {
    "Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s"
        .parse()
        .expect("static Noise params string is always valid")
}

// --- Managed state ----------------------------------------------------

struct PairingSession {
    pin: String,
    expires_at: Instant,
    attempts: u32,
}

pub struct P2pState {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    mdns: Option<ServiceDaemon>,
    pairing_session: Mutex<Option<PairingSession>>,
}

impl P2pState {
    pub fn new() -> Self {
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let mdns = match ServiceDaemon::new() {
            Ok(d) => Some(d),
            Err(e) => {
                log::warn!("p2p_sync: mDNS daemon failed to start, LAN discovery disabled: {e}");
                None
            }
        };
        Self {
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            mdns,
            pairing_session: Mutex::new(None),
        }
    }
}

// --- Wire types ---------------------------------------------------------

#[derive(Serialize, Deserialize)]
struct PeerIdentity {
    device_id: String,
    name: String,
    platform: String,
}

/// Never includes `app_setting` -- settings deliberately never sync between
/// devices (see docs/dev/p2p-sync.md's P2P LAN sync section).
#[derive(Serialize, Deserialize, Default)]
struct SyncPayload {
    reflection: Vec<import::ImportReflectionRow>,
    daily_task_list: Vec<import::ImportTaskListRow>,
    not_to_do_list: Vec<import::ImportNotToDoRow>,
    wellness_check: Vec<import::ImportWellnessCheckRow>,
    screen_time_session: Vec<import::ImportScreenTimeSessionRow>,
    bulk_edit_preset: Vec<import::ImportBulkEditPresetRow>,
    // Everything below is newer than the original six tables, so each is
    // `#[serde(default)]`: a payload from a peer on an older build lacks them
    // and must still deserialize.
    #[serde(default)]
    habit: Vec<import::ImportHabitRow>,
    #[serde(default)]
    habit_log: Vec<import::ImportHabitLogRow>,
    /// The tables this sender knows how to apply. The receiver only advances
    /// its cursors for tables listed here (see `cursors_for_peer`), so rows
    /// sent to an older peer that silently ignored them get sent again once
    /// it upgrades. Absent (an older peer) = `LEGACY_SYNCED_TABLES`.
    #[serde(default)]
    supported_tables: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncResult {
    /// Rows *received* from the peer and applied locally -- everything
    /// below this point in the struct describes the incoming side only.
    /// `sent_count` (a single total, not broken down per table -- the UI
    /// only ever shows it as one number) is the other half: rows this
    /// device sent to the peer. Without it, a sync that only moved data in
    /// the send direction (this device had a new change, the peer had
    /// nothing new to send back) reported "0 rows" even though it worked --
    /// confirmed as a real point of user confusion in live testing.
    pub sent_count: usize,
    pub reflection_count: usize,
    pub task_list_count: usize,
    pub not_to_do_list_count: usize,
    pub wellness_check_count: usize,
    pub screen_time_session_count: usize,
    pub merged_slot_count: usize,
    pub screen_time_duplicate_count: usize,
    pub wellness_check_duplicate_count: usize,
    pub bulk_edit_preset_count: usize,
    pub habit_count: usize,
    pub habit_log_count: usize,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredDevice {
    pub device_id: String,
    pub name: String,
    pub platform: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedDeviceInfo {
    pub device_id: String,
    pub name: String,
    pub platform: String,
    pub paired_at: String,
    pub last_sync_at: Option<String>,
    /// Populated by `get_paired_devices`/`browse_online_paired_devices` from
    /// a fresh mDNS browse -- not stored, always a live snapshot.
    pub online: bool,
    /// Per-device opt-in for `maybe_auto_sync`, local to this side's own
    /// copy of the pairing record -- never part of the sync payload. See
    /// `set_device_auto_sync_enabled`.
    pub auto_sync_enabled: bool,
}

// --- Small helpers --------------------------------------------------------

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hex_decode(s: &str) -> Result<Vec<u8>, String> {
    if s.len() % 2 != 0 {
        return Err("invalid hex string (odd length)".to_string());
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|e| e.to_string()))
        .collect()
}

fn random_numeric_pin(len: usize) -> String {
    use rand::Rng;
    let mut rng = rand::thread_rng();
    (0..len).map(|_| char::from(b'0' + rng.gen_range(0..10u8))).collect()
}

fn random_hex_id(bytes: usize) -> String {
    use rand::RngCore;
    let mut buf = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    hex_encode(&buf)
}

/// This device's own stable identity, generated lazily on first use and
/// cached in `app_setting` (key `p2p_device_id`) rather than via migration
/// SQL, which can't produce randomness. Mirrors breakit.rs's own
/// hand-rolled-random-string approach rather than pulling in a `uuid` crate.
pub async fn get_or_create_device_id(app: &AppHandle) -> Result<String, String> {
    let pool = db::open_direct_pool(app).await?;
    if let Some(id) = sqlx::query_scalar::<_, String>("SELECT value FROM app_setting WHERE key = 'p2p_device_id'")
        .fetch_optional(&pool)
        .await
        .map_err(|e| e.to_string())?
    {
        return Ok(id);
    }
    let id = random_hex_id(16);
    sqlx::query("INSERT INTO app_setting (key, value) VALUES ('p2p_device_id', ?)")
        .bind(&id)
        .execute(&pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(id)
}

async fn get_device_name(app: &AppHandle) -> String {
    let Ok(pool) = db::open_direct_pool(app).await else {
        return String::new();
    };
    sqlx::query_scalar::<_, String>("SELECT value FROM app_setting WHERE key = 'device_name'")
        .fetch_optional(&pool)
        .await
        .ok()
        .flatten()
        .unwrap_or_default()
}

fn platform_str() -> String {
    std::env::consts::OS.to_string()
}

/// `get_or_create_device_id`, retried with backoff -- **only** for
/// `advertise_self`'s startup call, which runs synchronously from `.setup()`
/// on every boot, including cold starts. `db::open_direct_pool` opens a
/// plain `sqlx` connection against `pomodoro.db`, which doesn't create the
/// file or apply migrations itself -- that only happens once
/// tauri-plugin-sql's own pool is actually used, which in practice means
/// "once the frontend's `getDb()`/`Database.load()` runs", an async
/// webview-boot round trip that this synchronous Rust setup path can easily
/// win on a cold start. Confirmed live on a real Android device: the very
/// first advertise_self attempt hit `SQLITE_CANTOPEN` (db file didn't exist
/// yet) -- the same class of race docs/dev/overlay.md already documents for
/// `breakit_config`'s cold-start config race, just one step earlier (the db
/// file itself, not just a missing row). Every other `db::open_direct_pool`
/// caller (import.rs's user-triggered import, this module's own
/// per-connection handlers) runs long after the app has been open and used,
/// so they never hit this -- advertise_self is the only caller that races
/// the very first moment of process startup.
async fn get_or_create_device_id_after_db_ready(app: &AppHandle) -> Result<String, String> {
    const MAX_ATTEMPTS: u32 = 10;
    const RETRY_DELAY: Duration = Duration::from_millis(750);

    let mut last_err = String::new();
    for attempt in 0..MAX_ATTEMPTS {
        match get_or_create_device_id(app).await {
            Ok(id) => return Ok(id),
            Err(e) => {
                last_err = e;
                tokio::time::sleep(RETRY_DELAY).await;
                let _ = attempt;
            }
        }
    }
    Err(last_err)
}

// --- Framing ---------------------------------------------------------------

async fn write_frame<W: AsyncWriteExt + Unpin>(w: &mut W, data: &[u8]) -> std::io::Result<()> {
    w.write_u32(data.len() as u32).await?;
    w.write_all(data).await
}

async fn read_frame<R: AsyncReadExt + Unpin>(r: &mut R, max_len: u32) -> std::io::Result<Vec<u8>> {
    let len = r.read_u32().await?;
    if len > max_len {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "frame exceeds max length"));
    }
    let mut buf = vec![0u8; len as usize];
    r.read_exact(&mut buf).await?;
    Ok(buf)
}

/// Serializes `value`, splits it into `PLAINTEXT_CHUNK`-sized pieces (a sync
/// payload can exceed Noise's single-message ceiling), and sends a small
/// header frame (chunk count) followed by one Noise-encrypted frame per
/// chunk.
async fn send_encrypted_json<T: Serialize, S: AsyncWriteExt + Unpin>(
    stream: &mut S,
    transport: &mut snow::TransportState,
    value: &T,
) -> Result<(), String> {
    let plaintext = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    let chunks: Vec<&[u8]> = if plaintext.is_empty() {
        vec![&plaintext[..]]
    } else {
        plaintext.chunks(PLAINTEXT_CHUNK).collect()
    };

    let mut buf = vec![0u8; NOISE_MAX_MSG];
    let header = (chunks.len() as u32).to_be_bytes();
    let n = transport.write_message(&header, &mut buf).map_err(|e| e.to_string())?;
    write_frame(stream, &buf[..n]).await.map_err(|e| e.to_string())?;

    for chunk in chunks {
        let n = transport.write_message(chunk, &mut buf).map_err(|e| e.to_string())?;
        write_frame(stream, &buf[..n]).await.map_err(|e| e.to_string())?;
    }
    Ok(())
}

async fn recv_encrypted_json<T: DeserializeOwned, S: AsyncReadExt + Unpin>(
    stream: &mut S,
    transport: &mut snow::TransportState,
) -> Result<T, String> {
    let header_ct = read_frame(stream, NOISE_MAX_MSG as u32 + 64).await.map_err(|e| e.to_string())?;
    let mut header_buf = vec![0u8; NOISE_MAX_MSG];
    let n = transport.read_message(&header_ct, &mut header_buf).map_err(|e| e.to_string())?;
    if n != 4 {
        return Err("malformed sync header".to_string());
    }
    let count = u32::from_be_bytes([header_buf[0], header_buf[1], header_buf[2], header_buf[3]]);

    let mut plaintext = Vec::new();
    let mut buf = vec![0u8; NOISE_MAX_MSG];
    for _ in 0..count {
        let ct = read_frame(stream, NOISE_MAX_MSG as u32 + 64).await.map_err(|e| e.to_string())?;
        let n = transport.read_message(&ct, &mut buf).map_err(|e| e.to_string())?;
        plaintext.extend_from_slice(&buf[..n]);
    }
    serde_json::from_slice(&plaintext).map_err(|e| e.to_string())
}

// --- LAN discovery (desktop: mdns-sd; Android: NsdManager via the bridge) --

/// Spawns advertising (or re-advertising) as a background task. Called from
/// `.setup()` at startup, and again via `resync_advertised_name` whenever
/// the frontend learns a real `device_name` -- either late, on cold start
/// (`ensureDeviceName` in db.ts runs async after the webview boots, which
/// can easily lose the race against this synchronous-from-setup() call --
/// same class of cold-start race as `get_or_create_device_id_after_db_ready`
/// above, confirmed live: a fresh Android install advertised with a blank
/// name because `get_device_name` read `app_setting.device_name` before
/// `ensureDeviceName` had written anything to it), or later, whenever the
/// user renames this device in Settings. All three platform variants
/// unregister any previous registration before registering fresh, making
/// repeat calls idempotent rather than erroring or leaving stale
/// duplicate entries.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn advertise_self(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let device_id = match get_or_create_device_id_after_db_ready(&app).await {
            Ok(id) => id,
            Err(e) => {
                log::error!("p2p_sync: couldn't determine device id, LAN advertisement skipped: {e}");
                return;
            }
        };
        let name = get_device_name(&app).await;
        let platform = platform_str();

        let mdns = match app.state::<P2pState>().mdns.clone() {
            Some(m) => m,
            None => return,
        };

        let host_name = format!("{device_id}.local.");
        // Fullname is deterministic (device_id never changes), so this can
        // be reconstructed rather than needing to track the prior
        // ServiceInfo -- errors here (nothing registered yet, the common
        // first-call case) are expected and harmless.
        let _ = mdns.unregister(&format!("{device_id}.{SERVICE_TYPE}"));

        let props: Vec<(&str, &str)> = vec![("device_id", device_id.as_str()), ("name", name.as_str()), ("platform", platform.as_str())];
        let info = match ServiceInfo::new(SERVICE_TYPE, &device_id, &host_name, "", PORT, &props[..]) {
            Ok(i) => i.enable_addr_auto(),
            Err(e) => {
                log::error!("p2p_sync: failed to build mDNS service info: {e}");
                return;
            }
        };
        match mdns.register(info) {
            Ok(()) => log::info!("p2p_sync: advertising as {device_id} ({name}) on the LAN"),
            Err(e) => log::error!("p2p_sync: failed to register mDNS service: {e}"),
        }
    });
}

#[cfg(target_os = "android")]
pub fn advertise_self(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let device_id = match get_or_create_device_id_after_db_ready(&app).await {
            Ok(id) => id,
            Err(e) => {
                log::error!("p2p_sync: couldn't determine device id, LAN advertisement skipped: {e}");
                return;
            }
        };
        let name = get_device_name(&app).await;
        let bridge = app.state::<crate::android_bridge::AndroidBridge<tauri::Wry>>();
        // Harmless no-op on the common first-call case (nothing registered
        // yet) -- see this function's doc comment on the desktop variant.
        if let Err(e) = bridge.unregister_p2p_service() {
            log::warn!("p2p_sync: NSD unregister-before-reregister failed (fine on first call): {e:?}");
        }
        match bridge.register_p2p_service(&device_id, &name, &platform_str(), PORT) {
            Ok(_) => log::info!("p2p_sync: NSD registration dispatched for {device_id} ({name})"),
            Err(e) => log::error!("p2p_sync: NSD registration failed: {e:?}"),
        }
    });
}

/// iOS advertises over Bonjour through `ios-bridge`'s P2pBonjour.swift --
/// structurally the same as the Android arm above (a native discovery API
/// under the same Rust TCP/Noise stack), for the same reason: `mdns-sd`'s raw
/// multicast sockets would need Apple's restricted multicast entitlement,
/// which a free personal team can't request anyway. See P2pBonjour.swift for
/// why `NetService` rather than Network.framework's NWListener/NWBrowser.
#[cfg(target_os = "ios")]
pub fn advertise_self(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let device_id = match get_or_create_device_id_after_db_ready(&app).await {
            Ok(id) => id,
            Err(e) => {
                log::error!("p2p_sync: couldn't determine device id, LAN advertisement skipped: {e}");
                return;
            }
        };
        let name = get_device_name(&app).await;
        let bridge = app.state::<crate::ios_bridge::IosBridge<tauri::Wry>>();
        // Harmless no-op on the common first-call case (nothing published
        // yet) -- see this function's doc comment on the desktop variant.
        if let Err(e) = bridge.unregister_p2p_service() {
            log::warn!("p2p_sync: Bonjour unpublish-before-republish failed (fine on first call): {e:?}");
        }
        match bridge.register_p2p_service(&device_id, &name, &platform_str(), PORT) {
            Ok(_) => log::info!("p2p_sync: Bonjour publish dispatched for {device_id} ({name})"),
            Err(e) => log::error!("p2p_sync: Bonjour publish failed: {e:?}"),
        }
    });
}

/// Called from the frontend once it knows the real `device_name` -- after
/// `ensureDeviceName()` resolves on boot, and after Settings saves a
/// user-edited device name -- so a peer's "Paired devices" list doesn't keep
/// showing a stale or blank name until this device's next restart. See
/// `advertise_self`'s doc comment for why the first advertisement so
/// commonly races an as-yet-unknown name.
#[tauri::command]
pub fn resync_advertised_name(app: AppHandle) {
    advertise_self(&app);
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
async fn browse_lan(app: &AppHandle, window: Duration) -> Result<Vec<(DiscoveredDevice, SocketAddr)>, String> {
    let mdns = app
        .state::<P2pState>()
        .mdns
        .clone()
        .ok_or_else(|| "LAN discovery is unavailable on this device".to_string())?;
    let receiver = mdns.browse(SERVICE_TYPE).map_err(|e| e.to_string())?;

    let mut found = Vec::new();
    let deadline = tokio::time::Instant::now() + window;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, receiver.recv_async()).await {
            Ok(Ok(ServiceEvent::ServiceResolved(info))) => {
                let device_id = info.get_property_val_str("device_id").unwrap_or_default().to_string();
                let name = info.get_property_val_str("name").unwrap_or_default().to_string();
                let platform = info.get_property_val_str("platform").unwrap_or_default().to_string();
                if device_id.is_empty() {
                    continue;
                }
                // Prefer IPv4: a peer can advertise both families, and an
                // IPv6 entry here is sometimes a globally-routable address
                // rather than a LAN-local one (confirmed live: the same
                // laptop resolved to its LAN IPv4 in one browse and a public
                // IPv6 in another) -- IPv4 is the reliable "same wifi" match
                // this feature actually assumes. `run_listener` binds both
                // families regardless, so an IPv6-only peer still works.
                let addresses = info.get_addresses();
                let addr = addresses.iter().find(|a| a.is_ipv4()).or_else(|| addresses.iter().next());
                if let Some(addr) = addr {
                    found.push((DiscoveredDevice { device_id, name, platform }, SocketAddr::new(*addr, info.get_port())));
                }
            }
            Ok(Ok(_)) => continue,
            Ok(Err(_)) => break,
            Err(_) => break,
        }
    }
    let _ = mdns.stop_browse(SERVICE_TYPE);
    Ok(found)
}

/// Shared by both mobile platforms: Android's `NsdManager` browse and iOS's
/// Bonjour browse deliberately resolve the *same* JSON, so this parser is the
/// one place either of them turns into `SocketAddr`s. Keeping it shared is
/// what stops the two from quietly drifting apart -- a difference here would
/// show up only as one platform silently finding no peers.
///
/// The payload is wrapped in `{"devices": [...]}` on both native sides, since
/// `Invoke.resolve()` takes an object rather than a bare array.
#[cfg(any(target_os = "android", target_os = "ios"))]
fn parse_discovered(value: &serde_json::Value) -> Vec<(DiscoveredDevice, SocketAddr)> {
    let entries = value.get("devices").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    let mut found = Vec::new();
    for entry in entries {
        let device_id = entry.get("deviceId").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let name = entry.get("name").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let platform = entry.get("platform").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let host = entry.get("host").and_then(|v| v.as_str()).unwrap_or_default();
        let port = entry.get("port").and_then(|v| v.as_u64()).unwrap_or(PORT as u64) as u16;
        if device_id.is_empty() || host.is_empty() {
            continue;
        }
        let Ok(ip) = host.parse() else { continue };
        found.push((DiscoveredDevice { device_id, name, platform }, SocketAddr::new(ip, port)));
    }
    found
}

#[cfg(target_os = "android")]
async fn browse_lan(app: &AppHandle, window: Duration) -> Result<Vec<(DiscoveredDevice, SocketAddr)>, String> {
    let bridge = app.state::<crate::android_bridge::AndroidBridge<tauri::Wry>>();
    let value = bridge
        .discover_p2p_services(window.as_millis() as u64)
        .map_err(|e| format!("{e:?}"))?;
    Ok(parse_discovered(&value))
}

/// iOS's Bonjour browse (P2pBonjour.swift). The peer count is logged because
/// on iOS it is the *only* observable signal that the Local Network
/// permission was denied: a denied browse returns no services and no error,
/// so it reads exactly like an empty wifi network all the way up to the UI.
#[cfg(target_os = "ios")]
async fn browse_lan(app: &AppHandle, window: Duration) -> Result<Vec<(DiscoveredDevice, SocketAddr)>, String> {
    let bridge = app.state::<crate::ios_bridge::IosBridge<tauri::Wry>>();
    let value = bridge
        .discover_p2p_services(window.as_millis() as u64)
        .map_err(|e| format!("{e:?}"))?;
    let found = parse_discovered(&value);
    log::info!("p2p_sync: Bonjour browse resolved {} peer(s)", found.len());
    Ok(found)
}

async fn resolve_peer(app: &AppHandle, device_id: &str) -> Result<SocketAddr, String> {
    let found = browse_lan(app, BROWSE_WINDOW).await?;
    found
        .into_iter()
        .find(|(d, _)| d.device_id == device_id)
        .map(|(_, addr)| addr)
        .ok_or_else(|| "device not found on the network (is it online and on the same wifi?)".to_string())
}

// --- DB access -------------------------------------------------------------

async fn already_paired_ids(app: &AppHandle) -> Result<Vec<String>, String> {
    let pool = db::open_direct_pool(app).await?;
    sqlx::query_scalar::<_, String>("SELECT device_id FROM paired_device")
        .fetch_all(&pool)
        .await
        .map_err(|e| e.to_string())
}

async fn load_paired_device_secret(app: &AppHandle, peer_device_id: &str) -> Result<String, String> {
    let pool = db::open_direct_pool(app).await?;
    let row = sqlx::query_scalar::<_, String>("SELECT shared_key FROM paired_device WHERE device_id = ?")
        .bind(peer_device_id)
        .fetch_optional(&pool)
        .await
        .map_err(|e| e.to_string())?;
    row.ok_or_else(|| format!("device {peer_device_id} is not paired with this device"))
}

/// Every table whose rows travel in a `SyncPayload`. Kept as one list so the
/// cursor bookkeeping below can't quietly fall out of step with the queries in
/// `build_delta_payload` -- a table present in one and missing from the other
/// would either never sync or re-send its whole history every time.
const SYNCED_TABLES: [&str; 8] = [
    "reflection",
    "daily_task_list",
    "not_to_do_list",
    "wellness_check",
    "screen_time_session",
    "bulk_edit_preset",
    "habit",
    "habit_log",
];

/// What a peer that sends no `supported_tables` (any build from before that
/// field existed) can apply.
const LEGACY_SYNCED_TABLES: [&str; 6] =
    ["reflection", "daily_task_list", "not_to_do_list", "wellness_check", "screen_time_session", "bulk_edit_preset"];

/// Narrows the cursors to save down to the tables the peer said it applies.
/// Without this, an older peer would silently drop the habit tables while
/// this side still advanced their cursors, so those rows would never be sent
/// again after the peer upgraded.
fn cursors_for_peer(new_cursors: SyncCursors, peer_supported: &[String]) -> SyncCursors {
    new_cursors
        .into_iter()
        .filter(|(table, _)| {
            if peer_supported.is_empty() {
                LEGACY_SYNCED_TABLES.contains(&table.as_str())
            } else {
                peer_supported.iter().any(|t| t == table)
            }
        })
        .collect()
}

/// Per-table `rev` high-water marks for one peer. A table with no entry has
/// never been synced with that peer, which reads as `0` -- and since migration
/// 28 seeds every existing row's rev from its rowid (so the lowest real rev is
/// 1), that naturally means "send everything", the same thing a NULL
/// `last_sync_at` used to mean.
type SyncCursors = std::collections::HashMap<String, i64>;

async fn load_sync_cursors(app: &AppHandle, peer_device_id: &str) -> Result<SyncCursors, String> {
    let pool = db::open_direct_pool(app).await?;
    let rows = sqlx::query_as::<_, (String, i64)>("SELECT table_name, last_rev FROM sync_cursor WHERE device_id = ?")
        .bind(peer_device_id)
        .fetch_all(&pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(rows.into_iter().collect())
}

async fn save_sync_cursors(app: &AppHandle, peer_device_id: &str, cursors: &SyncCursors) -> Result<(), String> {
    let pool = db::open_direct_pool(app).await?;
    for (table, rev) in cursors {
        sqlx::query(
            "INSERT INTO sync_cursor (device_id, table_name, last_rev) VALUES (?, ?, ?)
             ON CONFLICT(device_id, table_name) DO UPDATE SET last_rev = excluded.last_rev",
        )
        .bind(peer_device_id)
        .bind(table)
        .bind(rev)
        .execute(&pool)
        .await
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// `peer.name`/`peer.platform` arrive here as plaintext off the wire (the
/// `PeerIdentity` JSON exchanged during pairing, already protected in transit
/// by the surrounding Noise session -- see this module's doc comment) but are
/// encrypted at rest before landing in `paired_device`, same as every other
/// prose/identity column (crypto.rs). Encrypted fresh on every call, including
/// the `ON CONFLICT` update path (re-pairing an already-paired device), so
/// each write gets its own nonce rather than reusing one.
async fn save_paired_device(app: &AppHandle, peer: &PeerIdentity, shared_key_hex: &str, paired_at: &str) -> Result<(), String> {
    let pool = db::open_direct_pool(app).await?;
    let cipher = crate::crypto::FieldCipher::resolve(app).await?;
    let encrypted_name = cipher.encrypt(&peer.name).await?;
    let encrypted_platform = cipher.encrypt(&peer.platform).await?;
    sqlx::query(
        "INSERT INTO paired_device (device_id, name, platform, shared_key, paired_at, last_sync_at)
         VALUES (?, ?, ?, ?, ?, NULL)
         ON CONFLICT(device_id) DO UPDATE SET
            name = excluded.name, platform = excluded.platform,
            shared_key = excluded.shared_key, paired_at = excluded.paired_at",
    )
    .bind(&peer.device_id)
    .bind(&encrypted_name)
    .bind(&encrypted_platform)
    .bind(shared_key_hex)
    .bind(paired_at)
    .execute(&pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

async fn update_last_sync_at(app: &AppHandle, peer_device_id: &str, sync_started_at: &str) -> Result<(), String> {
    let pool = db::open_direct_pool(app).await?;
    sqlx::query("UPDATE paired_device SET last_sync_at = ? WHERE device_id = ?")
        .bind(sync_started_at)
        .bind(peer_device_id)
        .execute(&pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Selects every row each table has gained or had edited since this peer's
/// last successful sync, using the monotonic `rev` counter db.rs's schema adds
/// rather than a timestamp comparison.
///
/// **Why not timestamps**: `reflection.created_at`/`updated_at` are ciphertext
/// at rest now (crypto.rs), and random-nonce ciphertext supports no ordering,
/// so the old `COALESCE(updated_at, created_at) > ?` predicate can't run. A
/// counter is also strictly better for this job: it survives a backward system
/// clock jump (which used to strand rows below the cursor forever), and it
/// advances on every *local* write, so a row this device received from peer A
/// still forwards to peer C -- with timestamps it kept peer A's original
/// stamp and could already sit below C's cursor.
///
/// Returns the cursors to persist on success alongside the payload. The upper
/// bound is captured *before* each query and the query is bounded by it, so
/// the rows sent and the cursor advance always describe exactly the same set;
/// anything written mid-transfer lands above the bound and goes out next time
/// rather than being skipped.
async fn build_delta_payload(app: &AppHandle, cursors: &SyncCursors) -> Result<(SyncPayload, SyncCursors), String> {
    let pool = db::open_direct_pool(app).await?;

    let mut upper: SyncCursors = SyncCursors::new();
    for table in SYNCED_TABLES {
        let max: i64 = sqlx::query_scalar(&format!("SELECT COALESCE(MAX(rev), 0) FROM {table}"))
            .fetch_one(&pool)
            .await
            .map_err(|e| format!("couldn't read {table}'s rev high-water mark: {e}"))?;
        upper.insert(table.to_string(), max);
    }
    let bounds = |table: &str| (cursors.get(table).copied().unwrap_or(0), upper.get(table).copied().unwrap_or(0));
    // Every encrypted column below -- the three text columns, wellness_check's
    // four booleans, screen_time_session's app names, bulk_edit_preset's
    // fields, and reflection's created_at/updated_at -- is ciphertext at rest
    // (crypto.rs), and the two devices in a pair hold
    // entirely unrelated keys -- each one's key is local to it and never
    // exchanged, by design. So the sending side decrypts here and the
    // payload travels as plaintext *inside* the Noise session that already
    // encrypts and authenticates the whole transfer (see this module's doc
    // comment), and the receiving side re-encrypts under its own key via
    // import.rs. Shipping raw ciphertext instead would be unreadable garbage
    // on the far end.
    let cipher = crate::crypto::FieldCipher::resolve(app).await?;

    let (from, to) = bounds("reflection");
    let reflection_rows = sqlx::query_as::<_, (String, String, String, String)>(
        "SELECT created_at, slot_start_at, text, COALESCE(updated_at, created_at)
         FROM reflection WHERE rev > ? AND rev <= ?",
    )
    .bind(from)
    .bind(to)
    .fetch_all(&pool)
    .await
    .map_err(|e| e.to_string())?;
    // created_at/updated_at join text as ciphertext at rest, so all three
    // decrypt -- flattened into one batch rather than three calls, since on
    // Android each is a JNI hop into the Keystore (same shape wellness_check's
    // four booleans use below). `rev` itself is never sent: it's this device's
    // own local counter, meaningless on the far end, which assigns its own via
    // the triggers when import.rs writes the row (same exclusion as
    // app_id_hash).
    let reflection_values: Vec<String> = reflection_rows
        .iter()
        .flat_map(|(created_at, _, text, updated_at)| [text.clone(), created_at.clone(), updated_at.clone()])
        .collect();
    let reflection_values = cipher.decrypt_many(&reflection_values).await?;
    let reflection = reflection_rows
        .into_iter()
        .zip(reflection_values.chunks_exact(3))
        .map(|((_, slot_start_at, _, _), values)| import::ImportReflectionRow {
            created_at: values[1].clone(),
            slot_start_at,
            text: values[0].clone(),
            updated_at: Some(values[2].clone()),
        })
        .collect();

    let (from, to) = bounds("daily_task_list");
    let task_rows = sqlx::query_as::<_, (String, String, String)>(
        "SELECT date, content, updated_at FROM daily_task_list WHERE rev > ? AND rev <= ?",
    )
    .bind(from)
    .bind(to)
    .fetch_all(&pool)
    .await
    .map_err(|e| e.to_string())?;
    let task_contents: Vec<String> = task_rows.iter().map(|(_, content, _)| content.clone()).collect();
    let task_contents = cipher.decrypt_many(&task_contents).await?;
    let daily_task_list = task_rows
        .into_iter()
        .zip(task_contents)
        .map(|((date, _, updated_at), content)| import::ImportTaskListRow { date, content, updated_at })
        .collect();

    let (from, to) = bounds("not_to_do_list");
    let not_to_do_rows = sqlx::query_as::<_, (String, String, String)>(
        "SELECT date, content, updated_at FROM not_to_do_list WHERE rev > ? AND rev <= ?",
    )
    .bind(from)
    .bind(to)
    .fetch_all(&pool)
    .await
    .map_err(|e| e.to_string())?;
    let not_to_do_contents: Vec<String> = not_to_do_rows.iter().map(|(_, content, _)| content.clone()).collect();
    let not_to_do_contents = cipher.decrypt_many(&not_to_do_contents).await?;
    let not_to_do_list = not_to_do_rows
        .into_iter()
        .zip(not_to_do_contents)
        .map(|((date, _, updated_at), content)| import::ImportNotToDoRow { date, content, updated_at })
        .collect();

    let (from, to) = bounds("wellness_check");
    let wellness_rows = sqlx::query_as::<_, (String, String, String, String, String, String)>(
        "SELECT slot_start_at, relaxed_eyes, exercise, drank_water, washroom, created_at
         FROM wellness_check WHERE rev > ? AND rev <= ?",
    )
    .bind(from)
    .bind(to)
    .fetch_all(&pool)
    .await
    .map_err(|e| e.to_string())?;
    // Same decrypt-before-send treatment as the three text columns above --
    // flatten the four booleans across every row into one batch so a day's
    // worth of check-ins costs one decrypt_many call, not four.
    let wellness_values: Vec<String> = wellness_rows
        .iter()
        .flat_map(|(_, relaxed_eyes, exercise, drank_water, washroom, _)| {
            [relaxed_eyes.clone(), exercise.clone(), drank_water.clone(), washroom.clone()]
        })
        .collect();
    let wellness_values = cipher.decrypt_many(&wellness_values).await?;
    let wellness_check = wellness_rows
        .into_iter()
        .zip(wellness_values.chunks_exact(4))
        .map(|((slot_start_at, _, _, _, _, created_at), values)| {
            let parse = |s: &str| s.parse::<i64>().map_err(|e| format!("wellness_check value {s:?} isn't a valid boolean: {e}"));
            Ok::<_, String>(import::ImportWellnessCheckRow {
                slot_start_at,
                relaxed_eyes: parse(&values[0])?,
                exercise: parse(&values[1])?,
                drank_water: parse(&values[2])?,
                washroom: parse(&values[3])?,
                created_at,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;

    let (from, to) = bounds("screen_time_session");
    let screen_time_rows = sqlx::query_as::<_, (String, String, String, String, String, String)>(
        "SELECT app_id, display_name, platform, device_name, started_at, ended_at
         FROM screen_time_session WHERE rev > ? AND rev <= ?",
    )
    .bind(from)
    .bind(to)
    .fetch_all(&pool)
    .await
    .map_err(|e| e.to_string())?;
    // app_id/display_name are crypto.rs's usual random-nonce ciphertext (see
    // docs/dev/encryption.md's "Encryption at rest") -- decrypted here, same as the other
    // encrypted tables above, and never including app_id_hash: that column
    // is a blind index keyed to *this* device's own key, meaningless (and
    // potentially misleading, since two devices' hashes for the same app
    // never match) on the receiving side, which computes its own via
    // import.rs's import_screen_time_sessions instead.
    let screen_time_app_ids: Vec<String> = screen_time_rows.iter().map(|(app_id, ..)| app_id.clone()).collect();
    let screen_time_app_ids = cipher.decrypt_many(&screen_time_app_ids).await?;
    let screen_time_display_names: Vec<String> =
        screen_time_rows.iter().map(|(_, display_name, ..)| display_name.clone()).collect();
    let screen_time_display_names = cipher.decrypt_many(&screen_time_display_names).await?;
    let screen_time_session = screen_time_rows
        .into_iter()
        .zip(screen_time_app_ids)
        .zip(screen_time_display_names)
        .map(|(((_, _, platform, device_name, started_at, ended_at), app_id), display_name)| {
            import::ImportScreenTimeSessionRow { app_id, display_name, platform, device_name, started_at, ended_at }
        })
        .collect();

    let (from, to) = bounds("bulk_edit_preset");
    let preset_rows = sqlx::query_as::<_, (String, String, String, String, String, String, String)>(
        "SELECT id, name, start_time, end_time, text, created_at, updated_at
         FROM bulk_edit_preset WHERE rev > ? AND rev <= ?",
    )
    .bind(from)
    .bind(to)
    .fetch_all(&pool)
    .await
    .map_err(|e| e.to_string())?;
    // start_time/end_time/text are all ciphertext at rest -- decrypted here
    // like every other encrypted table above, flattening all three per row
    // into one batch (same shape wellness_check's four booleans use).
    let preset_values: Vec<String> = preset_rows
        .iter()
        .flat_map(|(_, _, start_time, end_time, text, _, _)| [start_time.clone(), end_time.clone(), text.clone()])
        .collect();
    let preset_values = cipher.decrypt_many(&preset_values).await?;
    let bulk_edit_preset = preset_rows
        .into_iter()
        .zip(preset_values.chunks_exact(3))
        .map(|((id, name, _, _, _, created_at, updated_at), values)| import::ImportBulkEditPresetRow {
            id,
            name,
            start_time: values[0].clone(),
            end_time: values[1].clone(),
            text: values[2].clone(),
            created_at,
            updated_at,
        })
        .collect();

    // Habits: every content column and both timestamps are ciphertext at
    // rest. Tombstones go out too (their content is already plain '', which
    // decrypt passes through) -- that's how a delete reaches the peer.
    let (from, to) = bounds("habit");
    let habit_rows = sqlx::query_as::<_, (String, String, String, String, String, i64, i64, i64, String, String)>(
        "SELECT id, name, emoji, color, target_days, sort_order, archived, deleted, created_at, updated_at
         FROM habit WHERE rev > ? AND rev <= ?",
    )
    .bind(from)
    .bind(to)
    .fetch_all(&pool)
    .await
    .map_err(|e| e.to_string())?;
    let habit_values: Vec<String> = habit_rows
        .iter()
        .flat_map(|(_, name, emoji, color, target, _, _, _, created_at, updated_at)| {
            [name.clone(), emoji.clone(), color.clone(), target.clone(), created_at.clone(), updated_at.clone()]
        })
        .collect();
    let habit_values = cipher.decrypt_many(&habit_values).await?;
    let habit = habit_rows
        .into_iter()
        .zip(habit_values.chunks_exact(6))
        .map(|((id, _, _, _, _, sort_order, archived, deleted, _, _), v)| import::ImportHabitRow {
            id,
            name: v[0].clone(),
            emoji: v[1].clone(),
            color: v[2].clone(),
            target_days: v[3].clone(),
            sort_order,
            archived: archived != 0,
            deleted: deleted != 0,
            created_at: v[4].clone(),
            updated_at: v[5].clone(),
        })
        .collect();

    let (from, to) = bounds("habit_log");
    let log_rows = sqlx::query_as::<_, (String, String, String, String, String, i64, String, String)>(
        "SELECT id, habit_id, log_date, log_time, note, deleted, created_at, updated_at
         FROM habit_log WHERE rev > ? AND rev <= ?",
    )
    .bind(from)
    .bind(to)
    .fetch_all(&pool)
    .await
    .map_err(|e| e.to_string())?;
    let log_values: Vec<String> = log_rows
        .iter()
        .flat_map(|(_, _, date, time, note, _, created_at, updated_at)| {
            [date.clone(), time.clone(), note.clone(), created_at.clone(), updated_at.clone()]
        })
        .collect();
    let log_values = cipher.decrypt_many(&log_values).await?;
    let habit_log = log_rows
        .into_iter()
        .zip(log_values.chunks_exact(5))
        .map(|((id, habit_id, _, _, _, deleted, _, _), v)| import::ImportHabitLogRow {
            id,
            habit_id,
            log_date: v[0].clone(),
            log_time: v[1].clone(),
            note: v[2].clone(),
            deleted: deleted != 0,
            created_at: v[3].clone(),
            updated_at: v[4].clone(),
        })
        .collect();

    Ok((
        SyncPayload {
            reflection,
            daily_task_list,
            not_to_do_list,
            wellness_check,
            screen_time_session,
            bulk_edit_preset,
            habit,
            habit_log,
            supported_tables: SYNCED_TABLES.iter().map(|t| t.to_string()).collect(),
        },
        upper,
    ))
}

async fn apply_payload(app: &AppHandle, payload: &SyncPayload) -> Result<SyncResult, String> {
    let pool = db::open_direct_pool(app).await?;
    // Incoming rows are plaintext (the peer decrypted them before sending --
    // see build_delta_payload); import.rs re-encrypts them under *this*
    // device's own key on the way into the database.
    let cipher = crate::crypto::FieldCipher::resolve(app).await?;
    let mut tx = pool.begin().await.map_err(|e| format!("failed to start sync-apply transaction: {e}"))?;

    let merged_slot_count =
        import::import_reflections(&mut tx, &cipher, &payload.reflection, import::ImportMode::Merge).await?;
    let wellness_check_duplicate_count =
        import::import_wellness_checks(&mut tx, &cipher, &payload.wellness_check, import::ImportMode::Merge).await?;

    let daily_task_rows: Vec<(&str, &str, &str)> =
        payload.daily_task_list.iter().map(|r| (r.date.as_str(), r.content.as_str(), r.updated_at.as_str())).collect();
    import::merge_import_day_rows(&mut tx, &cipher, "daily_task_list", &daily_task_rows, import::ImportMode::Merge)
        .await?;

    let not_to_do_rows: Vec<(&str, &str, &str)> =
        payload.not_to_do_list.iter().map(|r| (r.date.as_str(), r.content.as_str(), r.updated_at.as_str())).collect();
    import::merge_import_day_rows(&mut tx, &cipher, "not_to_do_list", &not_to_do_rows, import::ImportMode::Merge)
        .await?;

    let screen_time_duplicate_count =
        import::import_screen_time_sessions(&mut tx, &cipher, &payload.screen_time_session).await?;
    import::import_bulk_edit_presets(&mut tx, &cipher, &payload.bulk_edit_preset, import::ImportMode::Merge).await?;
    import::import_habit_data(&mut tx, &cipher, &payload.habit, &payload.habit_log, import::ImportMode::Merge).await?;

    // Every other write path to these two tables (saveTaskList/saveNotToDoList
    // in db.ts) broadcasts `tasklist://updated`/`nottodolist://updated` after
    // the write so any already-open window (main, or the break overlay, which
    // is precreated once and can stay mounted -- and un-remounted -- for an
    // entire session) picks up the edit live. A sync-applied merge writes the
    // same tables directly from Rust and has no such broadcast, so an overlay
    // that was already open before this sync landed kept showing whatever it
    // loaded at its own mount time through every break until the app was next
    // restarted -- a real instance of this reached a live break screen. Only
    // today's row matters, since that's the only date any open window holds
    // in memory; read the post-merge content back inside the same transaction
    // so the broadcast can't race a concurrent write to the same row.
    let today = Local::now().format("%Y-%m-%d").to_string();
    let today_task_list = if payload.daily_task_list.iter().any(|r| r.date == today) {
        let content: Option<String> = sqlx::query_scalar("SELECT content FROM daily_task_list WHERE date = ?")
            .bind(&today)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        match content {
            Some(c) => Some(cipher.decrypt(&c).await?),
            None => None,
        }
    } else {
        None
    };
    let today_not_to_do = if payload.not_to_do_list.iter().any(|r| r.date == today) {
        let content: Option<String> = sqlx::query_scalar("SELECT content FROM not_to_do_list WHERE date = ?")
            .bind(&today)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        match content {
            Some(c) => Some(cipher.decrypt(&c).await?),
            None => None,
        }
    } else {
        None
    };

    tx.commit().await.map_err(|e| format!("failed to commit sync-apply transaction: {e}"))?;

    // Emitted with the same event name/shape saveTaskList/saveNotToDoList use
    // (see db.ts's TaskListUpdate/NotToDoUpdate) so the existing
    // listenForTaskListUpdates/listenForNotToDoListUpdates listeners in every
    // window apply it unchanged. sourceLabel is deliberately a value no real
    // window label can equal, so every window (not just "other" windows)
    // applies the update -- this change didn't originate from any of them.
    if let Some(content) = today_task_list {
        let _ = app.emit(
            "tasklist://updated",
            serde_json::json!({ "date": today, "content": content, "sourceLabel": "" }),
        );
    }
    if let Some(content) = today_not_to_do {
        let _ = app.emit(
            "nottodolist://updated",
            serde_json::json!({ "date": today, "content": content, "sourceLabel": "" }),
        );
    }

    Ok(SyncResult {
        // Set by the caller (sync_with_device_inner) where the outgoing
        // payload is known; apply_payload only ever sees the incoming side.
        sent_count: 0,
        reflection_count: payload.reflection.len(),
        task_list_count: payload.daily_task_list.len(),
        not_to_do_list_count: payload.not_to_do_list.len(),
        wellness_check_count: payload.wellness_check.len(),
        screen_time_session_count: payload.screen_time_session.len(),
        merged_slot_count,
        screen_time_duplicate_count,
        wellness_check_duplicate_count,
        bulk_edit_preset_count: payload.bulk_edit_preset.len(),
        habit_count: payload.habit.len(),
        habit_log_count: payload.habit_log.len(),
    })
}

// --- TCP listener: accepts both pairing and sync connections --------------

/// Binds both IPv4 (`0.0.0.0`) and IPv6 (`[::]`) wildcard listeners and runs
/// an accept loop on each that binds successfully, rather than a single
/// IPv4-only listener -- confirmed live (real two-device test) that a peer
/// discovered via mDNS can resolve to *either* family, sometimes for the
/// same device across two separate browses (an mDNS responder can answer
/// with a global IPv6 address that isn't purely LAN-scoped). An IPv4-only
/// listener silently refuses any connection attempt that lands on the IPv6
/// address `browse_lan`/discovery happened to pick that time.
///
/// Whether the two binds conflict depends on the OS's default
/// `IPV6_V6ONLY` setting (Windows/macOS: separate by default, so both binds
/// succeed independently; Linux: often dual-stack by default, so the IPv6
/// bind alone already serves IPv4 traffic and the IPv4 bind fails with
/// "address in use") -- both outcomes are treated as success as long as at
/// least one listener is up.
pub async fn run_listener(app: AppHandle) {
    let v6 = TcpListener::bind(("::", PORT)).await.ok();
    let v4 = match TcpListener::bind(("0.0.0.0", PORT)).await {
        Ok(l) => Some(l),
        Err(e) if v6.is_some() => {
            // Very likely just the dual-stack-already-covers-it case
            // described above, not a real problem -- only worth a warning,
            // not an error, and only when it's not accompanied by the v6
            // bind also having failed (that combination is handled below).
            log::warn!("p2p_sync: IPv4 listener bind failed (IPv6 listener already covers this port on this OS, most likely): {e}");
            None
        }
        Err(e) => {
            log::error!("p2p_sync: failed to bind an IPv4 listener on port {PORT}, and no IPv6 listener is up either -- LAN pairing/sync will not work: {e}");
            None
        }
    };

    if v4.is_none() && v6.is_none() {
        return;
    }
    log::info!("p2p_sync: listening on port {PORT} (IPv4={}, IPv6={})", v4.is_some(), v6.is_some());

    if let Some(listener) = v4 {
        let app = app.clone();
        tauri::async_runtime::spawn(accept_loop(app, listener));
    }
    if let Some(listener) = v6 {
        tauri::async_runtime::spawn(accept_loop(app, listener));
    }
}

async fn accept_loop(app: AppHandle, listener: TcpListener) {
    loop {
        let (stream, peer_addr) = match listener.accept().await {
            Ok(v) => v,
            Err(e) => {
                log::warn!("p2p_sync: accept() failed: {e}");
                continue;
            }
        };
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            if let Err(e) = handle_connection(app, stream, peer_addr).await {
                log::warn!("p2p_sync: connection from {peer_addr} failed: {e}");
            }
        });
    }
}

async fn handle_connection(app: AppHandle, mut stream: TcpStream, peer_addr: SocketAddr) -> Result<(), String> {
    let mut tag = [0u8; 1];
    stream.read_exact(&mut tag).await.map_err(|e| e.to_string())?;
    match tag[0] {
        TAG_PAIRING => handle_pairing_responder(app, stream, peer_addr).await,
        TAG_SYNC => handle_sync_responder(app, stream, peer_addr).await,
        other => Err(format!("unknown connection tag {other}")),
    }
}

async fn handle_pairing_responder(app: AppHandle, mut stream: TcpStream, peer_addr: SocketAddr) -> Result<(), String> {
    let msg_b = read_frame(&mut stream, 4096).await.map_err(|e| e.to_string())?;

    let pin = {
        let state = app.state::<P2pState>();
        let mut guard = state.pairing_session.lock().unwrap();
        match guard.as_mut() {
            Some(session) if session.expires_at > Instant::now() && session.attempts < MAX_PAIRING_ATTEMPTS => {
                session.attempts += 1;
                Some(session.pin.clone())
            }
            _ => None,
        }
    };

    let pin = match pin {
        Some(p) => p,
        None => {
            let mut resp = vec![0x01u8];
            resp.extend_from_slice(b"not accepting pairing right now");
            let _ = write_frame(&mut stream, &resp).await;
            return Err(format!("rejected pairing attempt from {peer_addr}: no open pairing session"));
        }
    };

    let password = Password::new(pin.as_bytes());
    let id_a = Identity::new(b"reflectodoro-pairing-host");
    let id_b = Identity::new(b"reflectodoro-pairing-joiner");
    let (s2_a, msg_a) = Spake2::<Ed25519Group>::start_a(&password, &id_a, &id_b);

    let mut resp = vec![0x00u8];
    resp.extend_from_slice(&msg_a);
    write_frame(&mut stream, &resp).await.map_err(|e| e.to_string())?;

    let key = s2_a.finish(&msg_b).map_err(|e| format!("spake2 finish failed: {e:?}"))?;

    let mut hs = snow::Builder::new(noise_params())
        .psk(0, &key)
        .build_responder()
        .map_err(|e| e.to_string())?;
    let msg1 = read_frame(&mut stream, NOISE_MAX_MSG as u32 + 64).await.map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; NOISE_MAX_MSG];
    if hs.read_message(&msg1, &mut buf).is_err() {
        // Wrong PIN: this device's derived key differs from the joiner's, so
        // the Noise AEAD tag fails to verify -- see this module's doc
        // comment's "Security model" section. The attempt above already
        // counted against MAX_PAIRING_ATTEMPTS.
        return Err(format!("pairing handshake failed from {peer_addr}: PIN mismatch"));
    }
    let mut buf2 = vec![0u8; NOISE_MAX_MSG];
    let n = hs.write_message(&[], &mut buf2).map_err(|e| e.to_string())?;
    write_frame(&mut stream, &buf2[..n]).await.map_err(|e| e.to_string())?;
    let mut transport = hs.into_transport_mode().map_err(|e| e.to_string())?;

    let self_id = get_or_create_device_id(&app).await?;
    let self_name = get_device_name(&app).await;
    let self_identity = PeerIdentity { device_id: self_id, name: self_name, platform: platform_str() };

    let peer_identity: PeerIdentity = recv_encrypted_json(&mut stream, &mut transport).await?;
    send_encrypted_json(&mut stream, &mut transport, &self_identity).await?;

    let shared_key_hex = hex_encode(&key);
    let paired_at = now_iso();
    save_paired_device(&app, &peer_identity, &shared_key_hex, &paired_at).await?;

    // One successful pairing closes the window -- caps how many devices can
    // pair against a single PIN broadcast to exactly one.
    {
        let state = app.state::<P2pState>();
        *state.pairing_session.lock().unwrap() = None;
    }

    log::info!("p2p_sync: paired with {} ({})", peer_identity.name, peer_identity.device_id);
    Ok(())
}

async fn handle_sync_responder(app: AppHandle, mut stream: TcpStream, peer_addr: SocketAddr) -> Result<(), String> {
    let dialer_id_bytes = read_frame(&mut stream, 256).await.map_err(|e| e.to_string())?;
    let dialer_id = String::from_utf8(dialer_id_bytes).map_err(|e| e.to_string())?;

    let shared_key_hex = load_paired_device_secret(&app, &dialer_id)
        .await
        .map_err(|e| format!("sync attempt from unpaired device {dialer_id} ({peer_addr}): {e}"))?;
    let key = hex_decode(&shared_key_hex)?;

    let mut hs = snow::Builder::new(noise_params())
        .psk(0, &key)
        .build_responder()
        .map_err(|e| e.to_string())?;
    let msg1 = read_frame(&mut stream, NOISE_MAX_MSG as u32 + 64).await.map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; NOISE_MAX_MSG];
    hs.read_message(&msg1, &mut buf).map_err(|e| format!("sync handshake failed from {dialer_id}: {e}"))?;
    let mut buf2 = vec![0u8; NOISE_MAX_MSG];
    let n = hs.write_message(&[], &mut buf2).map_err(|e| e.to_string())?;
    write_frame(&mut stream, &buf2[..n]).await.map_err(|e| e.to_string())?;
    let mut transport = hs.into_transport_mode().map_err(|e| e.to_string())?;

    // last_sync_at is no longer the delta cursor (that's `sync_cursor` now),
    // but it still drives the paired-device list's "last synced" display and
    // maybe_auto_sync's MIN_AUTO_SYNC_GAP throttle, so it's still recorded.
    let sync_started_at = now_iso();
    let cursors = load_sync_cursors(&app, &dialer_id).await?;

    let incoming: SyncPayload = recv_encrypted_json(&mut stream, &mut transport).await?;
    let (outgoing, new_cursors) = build_delta_payload(&app, &cursors).await?;
    let sent_count = sync_payload_row_count(&outgoing);
    send_encrypted_json(&mut stream, &mut transport, &outgoing).await?;

    let received_count = sync_payload_row_count(&incoming);
    apply_payload(&app, &incoming).await?;
    save_sync_cursors(&app, &dialer_id, &cursors_for_peer(new_cursors, &incoming.supported_tables)).await?;
    update_last_sync_at(&app, &dialer_id, &sync_started_at).await?;

    log::info!("p2p_sync: completed inbound sync with {dialer_id} (sent={sent_count}, received={received_count})");
    Ok(())
}

// --- Tauri commands (dialer side / frontend-facing) ------------------------

/// Opens a `PAIRING_WINDOW`-long pairing session and returns the PIN to
/// show the user. Only one session is tracked at a time -- starting a new
/// one replaces (invalidates) any still-open previous one.
#[tauri::command]
pub async fn start_pairing(app: AppHandle) -> Result<String, String> {
    let pin = random_numeric_pin(6);
    let state = app.state::<P2pState>();
    *state.pairing_session.lock().unwrap() = Some(PairingSession {
        pin: pin.clone(),
        expires_at: Instant::now() + PAIRING_WINDOW,
        attempts: 0,
    });
    log::info!("p2p_sync: start_pairing: pairing window open for {PAIRING_WINDOW:?}");
    Ok(pin)
}

/// Closes an open pairing session early (e.g. the user backed out of the
/// "Pair a new device" dialog before entering a PIN anywhere).
#[tauri::command]
pub fn cancel_pairing(app: AppHandle) {
    let state = app.state::<P2pState>();
    *state.pairing_session.lock().unwrap() = None;
}

/// Devices currently advertising on the LAN that aren't already paired with
/// this one -- the list the "Pair a new device" flow picks a target from.
#[tauri::command]
pub async fn browse_pairing_candidates(app: AppHandle) -> Result<Vec<DiscoveredDevice>, String> {
    let self_id = get_or_create_device_id(&app).await?;
    let paired = already_paired_ids(&app).await?;
    let found = browse_lan(&app, BROWSE_WINDOW).await?;
    let candidates: Vec<DiscoveredDevice> = found
        .into_iter()
        .map(|(d, _)| d)
        .filter(|d| d.device_id != self_id && !paired.contains(&d.device_id))
        .collect();
    log::info!("p2p_sync: browse_pairing_candidates: found {} candidate(s)", candidates.len());
    Ok(candidates)
}

/// Dials `device_id` (found via a prior `browse_pairing_candidates` call)
/// and runs the joiner side of the SPAKE2+Noise pairing handshake using
/// `pin` -- the PIN shown on the *other* device's "Pair a new device"
/// screen. Logs entry/outcome (`confirm_pairing_inner` does the actual
/// work) -- this is the dialer side of pairing, which previously had zero
/// log visibility on failure (only the responder side logged anything),
/// making a failed pairing attempt from either device hard to diagnose.
#[tauri::command]
pub async fn confirm_pairing(app: AppHandle, device_id: String, pin: String) -> Result<PairedDeviceInfo, String> {
    log::info!("p2p_sync: confirm_pairing: dialing {device_id}");
    match confirm_pairing_inner(&app, &device_id, &pin).await {
        Ok(info) => {
            log::info!("p2p_sync: confirm_pairing: paired with {} ({})", info.name, info.device_id);
            Ok(info)
        }
        Err(e) => {
            log::warn!("p2p_sync: confirm_pairing: failed pairing with {device_id}: {e}");
            Err(e)
        }
    }
}

async fn confirm_pairing_inner(app: &AppHandle, device_id: &str, pin: &str) -> Result<PairedDeviceInfo, String> {
    let peer_addr = resolve_peer(app, device_id).await?;
    log::info!("p2p_sync: confirm_pairing: resolved {device_id} at {peer_addr}");

    let mut stream = TcpStream::connect(peer_addr).await.map_err(|e| e.to_string())?;
    stream.write_u8(TAG_PAIRING).await.map_err(|e| e.to_string())?;

    let password = Password::new(pin.as_bytes());
    let id_a = Identity::new(b"reflectodoro-pairing-host");
    let id_b = Identity::new(b"reflectodoro-pairing-joiner");
    let (s2_b, msg_b) = Spake2::<Ed25519Group>::start_b(&password, &id_a, &id_b);
    write_frame(&mut stream, &msg_b).await.map_err(|e| e.to_string())?;

    let resp = read_frame(&mut stream, 4096).await.map_err(|e| e.to_string())?;
    let (status, rest) = resp.split_first().ok_or("empty pairing response")?;
    if *status != 0x00 {
        return Err(String::from_utf8_lossy(rest).to_string());
    }
    let key = s2_b.finish(rest).map_err(|_| "pairing failed -- incorrect PIN".to_string())?;

    let mut hs = snow::Builder::new(noise_params())
        .psk(0, &key)
        .build_initiator()
        .map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; NOISE_MAX_MSG];
    let n = hs.write_message(&[], &mut buf).map_err(|e| e.to_string())?;
    write_frame(&mut stream, &buf[..n]).await.map_err(|e| e.to_string())?;
    let msg2 = read_frame(&mut stream, NOISE_MAX_MSG as u32 + 64).await.map_err(|e| e.to_string())?;
    let mut buf2 = vec![0u8; NOISE_MAX_MSG];
    hs.read_message(&msg2, &mut buf2).map_err(|_| "pairing failed -- incorrect PIN".to_string())?;
    let mut transport = hs.into_transport_mode().map_err(|e| e.to_string())?;

    let self_id = get_or_create_device_id(&app).await?;
    let self_name = get_device_name(&app).await;
    let self_identity = PeerIdentity { device_id: self_id, name: self_name, platform: platform_str() };

    send_encrypted_json(&mut stream, &mut transport, &self_identity).await?;
    let peer_identity: PeerIdentity = recv_encrypted_json(&mut stream, &mut transport).await?;

    let shared_key_hex = hex_encode(&key);
    let paired_at = now_iso();
    save_paired_device(&app, &peer_identity, &shared_key_hex, &paired_at).await?;

    Ok(PairedDeviceInfo {
        device_id: peer_identity.device_id,
        name: peer_identity.name,
        platform: peer_identity.platform,
        paired_at,
        last_sync_at: None,
        online: true,
        auto_sync_enabled: false,
    })
}

/// Every paired device, each annotated with whether it's currently visible
/// on the LAN (a fresh short browse, not a stored flag).
///
/// `name`/`platform` are ciphertext at rest (crypto.rs), which has no usable
/// ordering, so the `ORDER BY name COLLATE NOCASE` this used to do in SQL
/// can't run anymore -- decrypt first, then sort the small in-memory list
/// instead. Cheap here (a user has at most a handful of paired devices),
/// unlike `bulk_edit_preset.name`, which stays plaintext specifically because
/// `getBulkEditPresets` sorts a potentially larger list in SQL.
#[tauri::command]
pub async fn get_paired_devices(app: AppHandle) -> Result<Vec<PairedDeviceInfo>, String> {
    let pool = db::open_direct_pool(&app).await?;
    let rows = sqlx::query_as::<_, (String, String, String, String, Option<String>, bool)>(
        "SELECT device_id, name, platform, paired_at, last_sync_at, auto_sync_enabled FROM paired_device",
    )
    .fetch_all(&pool)
    .await
    .map_err(|e| e.to_string())?;

    let cipher = crate::crypto::FieldCipher::resolve(&app).await?;
    let names: Vec<String> = rows.iter().map(|r| r.1.clone()).collect();
    let platforms: Vec<String> = rows.iter().map(|r| r.2.clone()).collect();
    let decrypted_names = cipher.decrypt_many(&names).await?;
    let decrypted_platforms = cipher.decrypt_many(&platforms).await?;

    let online_ids: Vec<String> = browse_lan(&app, BROWSE_WINDOW)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|(d, _)| d.device_id)
        .collect();

    let mut devices: Vec<PairedDeviceInfo> = rows
        .into_iter()
        .zip(decrypted_names)
        .zip(decrypted_platforms)
        .map(|(((device_id, _, _, paired_at, last_sync_at, auto_sync_enabled), name), platform)| {
            let online = online_ids.contains(&device_id);
            PairedDeviceInfo { device_id, name, platform, paired_at, last_sync_at, online, auto_sync_enabled }
        })
        .collect();
    devices.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    Ok(devices)
}

/// Flips a paired device's opt-in for `maybe_auto_sync`. Local-only: never
/// touches the peer, never part of the sync payload (see
/// `PairedDeviceInfo::auto_sync_enabled`'s doc comment).
#[tauri::command]
pub async fn set_device_auto_sync_enabled(
    app: AppHandle,
    device_id: String,
    enabled: bool,
) -> Result<(), String> {
    let pool = db::open_direct_pool(&app).await?;
    sqlx::query("UPDATE paired_device SET auto_sync_enabled = ? WHERE device_id = ?")
        .bind(enabled)
        .bind(&device_id)
        .execute(&pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Just the currently-online subset -- what the "Import from device"
/// dropdown populates itself from.
#[tauri::command]
pub async fn browse_online_paired_devices(app: AppHandle) -> Result<Vec<PairedDeviceInfo>, String> {
    Ok(get_paired_devices(app).await?.into_iter().filter(|d| d.online).collect())
}

#[tauri::command]
pub async fn forget_paired_device(app: AppHandle, device_id: String) -> Result<(), String> {
    let pool = db::open_direct_pool(&app).await?;
    sqlx::query("DELETE FROM paired_device WHERE device_id = ?")
        .bind(&device_id)
        .execute(&pool)
        .await
        .map_err(|e| e.to_string())?;
    // sync_cursor has no FK to paired_device (sqlx enables foreign_keys by
    // default, and a cascade would be one more thing to reason about for a
    // two-line delete), so its rows are cleared explicitly. Leaving them
    // behind would make a later re-pair silently skip everything the old
    // pairing had already sent.
    sqlx::query("DELETE FROM sync_cursor WHERE device_id = ?")
        .bind(&device_id)
        .execute(&pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Runs the dialer (initiator) side of a sync session with an already-paired
/// device: connects, authenticates+encrypts via Noise keyed by the stored
/// pairing secret, exchanges deltas since this pair's `last_sync_at`, and
/// applies what it receives -- always `ImportMode::Merge`, never `Replace`.
/// Logs entry/outcome, same reasoning as `confirm_pairing`.
#[tauri::command]
pub async fn sync_with_device(app: AppHandle, device_id: String) -> Result<SyncResult, String> {
    log::info!("p2p_sync: sync_with_device: starting sync with {device_id}");
    match sync_with_device_inner(&app, &device_id).await {
        Ok(result) => {
            log::info!(
                "p2p_sync: sync_with_device: completed with {device_id} (sent={}, received: reflection={} task_list={} not_to_do_list={} wellness_check={} screen_time_session={})",
                result.sent_count,
                result.reflection_count,
                result.task_list_count,
                result.not_to_do_list_count,
                result.wellness_check_count,
                result.screen_time_session_count,
            );
            Ok(result)
        }
        Err(e) => {
            log::warn!("p2p_sync: sync_with_device: failed syncing with {device_id}: {e}");
            Err(e)
        }
    }
}

async fn sync_with_device_inner(app: &AppHandle, device_id: &str) -> Result<SyncResult, String> {
    let peer_addr = resolve_peer(app, device_id).await?;
    log::info!("p2p_sync: sync_with_device: resolved {device_id} at {peer_addr}");
    let shared_key_hex = load_paired_device_secret(app, device_id).await?;
    let key = hex_decode(&shared_key_hex)?;
    let self_id = get_or_create_device_id(app).await?;

    let mut stream = TcpStream::connect(peer_addr).await.map_err(|e| e.to_string())?;
    stream.write_u8(TAG_SYNC).await.map_err(|e| e.to_string())?;
    write_frame(&mut stream, self_id.as_bytes()).await.map_err(|e| e.to_string())?;

    let mut hs = snow::Builder::new(noise_params())
        .psk(0, &key)
        .build_initiator()
        .map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; NOISE_MAX_MSG];
    let n = hs.write_message(&[], &mut buf).map_err(|e| e.to_string())?;
    write_frame(&mut stream, &buf[..n]).await.map_err(|e| e.to_string())?;
    let msg2 = read_frame(&mut stream, NOISE_MAX_MSG as u32 + 64).await.map_err(|e| e.to_string())?;
    let mut buf2 = vec![0u8; NOISE_MAX_MSG];
    hs.read_message(&msg2, &mut buf2).map_err(|e| e.to_string())?;
    let mut transport = hs.into_transport_mode().map_err(|e| e.to_string())?;

    // Captured before querying deltas (not "now" after the transfer
    // completes) -- so nothing created mid-transfer is missed on the next
    // sync, same snapshot-then-query pattern the file-based export already
    // uses. The responder does the same in handle_sync_responder.
    let sync_started_at = now_iso();

    let cursors = load_sync_cursors(app, device_id).await?;
    let (outgoing, new_cursors) = build_delta_payload(&app, &cursors).await?;
    let sent_count = sync_payload_row_count(&outgoing);
    send_encrypted_json(&mut stream, &mut transport, &outgoing).await?;
    let incoming: SyncPayload = recv_encrypted_json(&mut stream, &mut transport).await?;

    let result = apply_payload(&app, &incoming).await?;
    save_sync_cursors(&app, device_id, &cursors_for_peer(new_cursors, &incoming.supported_tables)).await?;
    update_last_sync_at(&app, &device_id, &sync_started_at).await?;

    Ok(SyncResult { sent_count, ..result })
}

fn sync_payload_row_count(payload: &SyncPayload) -> usize {
    payload.reflection.len()
        + payload.daily_task_list.len()
        + payload.not_to_do_list.len()
        + payload.wellness_check.len()
        + payload.screen_time_session.len()
        + payload.bulk_edit_preset.len()
        + payload.habit.len()
        + payload.habit_log.len()
}

/// Minimum time between automatic syncs with the same device. Guards
/// against `maybe_auto_sync` firing twice in quick succession when
/// lib.rs's `run_scheduler` resets `last_phase = None` and re-evaluates
/// the transition branch within seconds of a previous evaluation (a
/// snooze expiring mid-Break, or the suspend/hibernate-gap recovery path)
/// -- not sized against the normal ~25-30 minute break cadence, which
/// wouldn't double-fire on its own.
fn min_auto_sync_gap() -> chrono::Duration {
    chrono::Duration::minutes(10)
}

/// Attempts an automatic sync with every online, opted-in paired device,
/// gated behind a cheap local existence check so a process with nothing
/// opted in never performs the mDNS browse below (no network activity at
/// all, just a local SQLite read) -- see docs/dev/p2p-sync.md's "P2P LAN sync" for the
/// full battery-cost reasoning. Called fire-and-forget from two wake-ups
/// the app already incurs regardless of this feature: `run_scheduler`'s
/// break-boundary phase transition (lib.rs) and the main window regaining
/// focus (`attempt_auto_sync` below) -- never from a dedicated timer, wake
/// lock, or foreground service of its own.
pub async fn maybe_auto_sync(app: AppHandle) {
    let pool = match db::open_direct_pool(&app).await {
        Ok(p) => p,
        Err(e) => {
            log::warn!("p2p_sync: maybe_auto_sync: pool open failed: {e}");
            return;
        }
    };
    let any_enabled: i64 = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM paired_device WHERE auto_sync_enabled = 1)",
    )
    .fetch_one(&pool)
    .await
    .unwrap_or(0);
    if any_enabled == 0 {
        return;
    }

    let devices = match get_paired_devices(app.clone()).await {
        Ok(d) => d,
        Err(e) => {
            log::warn!("p2p_sync: maybe_auto_sync: list failed: {e}");
            return;
        }
    };
    let now = Utc::now();
    let gap = min_auto_sync_gap();
    for device in devices.into_iter().filter(|d| d.online && d.auto_sync_enabled) {
        let due = device
            .last_sync_at
            .as_deref()
            .and_then(|s| s.parse::<DateTime<Utc>>().ok())
            .map_or(true, |last| now - last > gap);
        if !due {
            continue;
        }
        // sync_with_device already logs its own entry/outcome.
        let _ = sync_with_device(app.clone(), device.device_id.clone()).await;
        if let Err(e) = app.emit("p2p-sync://auto-completed", &device.device_id) {
            log::warn!("p2p_sync: maybe_auto_sync: failed to emit auto-completed event: {e}");
        }
    }
}

/// Thin command wrapper so the frontend can trigger the same check on
/// window focus (`+page.svelte`'s existing `onWindowFocus`) without waiting
/// for the next break boundary -- e.g. a desktop user who closes the app
/// before ever reaching a break would otherwise get zero auto-syncs that
/// day. Fire-and-forget, same as the break-boundary trigger.
#[tauri::command]
pub async fn attempt_auto_sync(app: AppHandle) {
    tauri::async_runtime::spawn(maybe_auto_sync(app));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursors_are_only_saved_for_tables_the_peer_applies() {
        let all: SyncCursors = SYNCED_TABLES.iter().map(|t| (t.to_string(), 5)).collect();

        let legacy = cursors_for_peer(all.clone(), &[]);
        assert_eq!(legacy.len(), LEGACY_SYNCED_TABLES.len());
        assert!(!legacy.contains_key("habit") && !legacy.contains_key("habit_log"));

        let current: Vec<String> = SYNCED_TABLES.iter().map(|t| t.to_string()).collect();
        assert_eq!(cursors_for_peer(all, &current).len(), SYNCED_TABLES.len());
    }

    #[test]
    fn a_payload_from_an_older_peer_still_deserializes() {
        let old = r#"{"reflection":[],"daily_task_list":[],"not_to_do_list":[],"wellness_check":[],"screen_time_session":[],"bulk_edit_preset":[]}"#;
        let payload: SyncPayload = serde_json::from_str(old).unwrap();
        assert!(payload.habit.is_empty() && payload.supported_tables.is_empty());
    }

    #[test]
    fn hex_round_trips() {
        let bytes = [0u8, 1, 254, 255, 16, 128];
        assert_eq!(hex_decode(&hex_encode(&bytes)).unwrap(), bytes);
    }

    #[test]
    fn hex_decode_rejects_odd_length() {
        assert!(hex_decode("abc").is_err());
    }

    #[test]
    fn random_pin_is_right_length_and_numeric() {
        let pin = random_numeric_pin(6);
        assert_eq!(pin.len(), 6);
        assert!(pin.chars().all(|c| c.is_ascii_digit()));
    }

    #[tokio::test]
    async fn frame_round_trips_over_a_duplex_stream() {
        let (mut a, mut b) = tokio::io::duplex(4096);
        let payload = b"hello reflectodoro".to_vec();
        write_frame(&mut a, &payload).await.unwrap();
        let received = read_frame(&mut b, 4096).await.unwrap();
        assert_eq!(received, payload);
    }

    #[tokio::test]
    async fn read_frame_rejects_a_frame_over_the_max_length() {
        let (mut a, mut b) = tokio::io::duplex(4096);
        write_frame(&mut a, &[0u8; 100]).await.unwrap();
        let result = read_frame(&mut b, 50).await;
        assert!(result.is_err());
    }

    /// The core security property from this module's doc comment: matching
    /// PINs on both sides derive the same SPAKE2 key, and that key lets the
    /// following Noise handshake complete -- while a wrong PIN on one side
    /// derives a *different* key, which makes the Noise handshake fail
    /// outright (the AEAD tag doesn't verify) rather than silently
    /// succeeding with mismatched keys.
    #[test]
    fn matching_pins_derive_the_same_key_and_complete_the_noise_handshake() {
        let id_a = Identity::new(b"reflectodoro-pairing-host");
        let id_b = Identity::new(b"reflectodoro-pairing-joiner");

        let (s2_a, msg_a) = Spake2::<Ed25519Group>::start_a(&Password::new(b"123456"), &id_a, &id_b);
        let (s2_b, msg_b) = Spake2::<Ed25519Group>::start_b(&Password::new(b"123456"), &id_a, &id_b);

        let key_a = s2_a.finish(&msg_b).unwrap();
        let key_b = s2_b.finish(&msg_a).unwrap();
        assert_eq!(key_a, key_b, "matching PINs must derive identical keys");

        let params = noise_params();
        let mut initiator = snow::Builder::new(params.clone()).psk(0, &key_b).build_initiator().unwrap();
        let mut responder = snow::Builder::new(params).psk(0, &key_a).build_responder().unwrap();

        let mut buf1 = vec![0u8; NOISE_MAX_MSG];
        let n1 = initiator.write_message(&[], &mut buf1).unwrap();
        let mut buf2 = vec![0u8; NOISE_MAX_MSG];
        responder.read_message(&buf1[..n1], &mut buf2).expect("responder must accept the initiator's first message");

        let mut buf3 = vec![0u8; NOISE_MAX_MSG];
        let n3 = responder.write_message(&[], &mut buf3).unwrap();
        let mut buf4 = vec![0u8; NOISE_MAX_MSG];
        initiator.read_message(&buf3[..n3], &mut buf4).expect("initiator must accept the responder's reply");

        assert!(initiator.into_transport_mode().is_ok());
        assert!(responder.into_transport_mode().is_ok());
    }

    #[test]
    fn mismatched_pins_fail_the_noise_handshake_rather_than_silently_diverging() {
        let id_a = Identity::new(b"reflectodoro-pairing-host");
        let id_b = Identity::new(b"reflectodoro-pairing-joiner");

        let (s2_a, msg_a) = Spake2::<Ed25519Group>::start_a(&Password::new(b"111111"), &id_a, &id_b);
        let (s2_b, msg_b) = Spake2::<Ed25519Group>::start_b(&Password::new(b"999999"), &id_a, &id_b);

        let key_a = s2_a.finish(&msg_b).unwrap();
        let key_b = s2_b.finish(&msg_a).unwrap();
        assert_ne!(key_a, key_b, "different PINs must derive different keys");

        let params = noise_params();
        let mut initiator = snow::Builder::new(params.clone()).psk(0, &key_b).build_initiator().unwrap();
        let mut responder = snow::Builder::new(params).psk(0, &key_a).build_responder().unwrap();

        let mut buf1 = vec![0u8; NOISE_MAX_MSG];
        let n1 = initiator.write_message(&[], &mut buf1).unwrap();
        let mut buf2 = vec![0u8; NOISE_MAX_MSG];
        let result = responder.read_message(&buf1[..n1], &mut buf2);
        assert!(result.is_err(), "a mismatched key must make the Noise handshake fail, not silently succeed");
    }

    #[tokio::test]
    async fn encrypted_json_round_trips_including_a_multi_chunk_payload() {
        let id_a = Identity::new(b"a");
        let id_b = Identity::new(b"b");
        let (s2_a, msg_a) = Spake2::<Ed25519Group>::start_a(&Password::new(b"pw"), &id_a, &id_b);
        let (s2_b, msg_b) = Spake2::<Ed25519Group>::start_b(&Password::new(b"pw"), &id_a, &id_b);
        let key_a = s2_a.finish(&msg_b).unwrap();
        let key_b = s2_b.finish(&msg_a).unwrap();

        let params = noise_params();
        let mut hs_a = snow::Builder::new(params.clone()).psk(0, &key_a).build_initiator().unwrap();
        let mut hs_b = snow::Builder::new(params).psk(0, &key_b).build_responder().unwrap();
        let mut buf = vec![0u8; NOISE_MAX_MSG];
        let n = hs_a.write_message(&[], &mut buf).unwrap();
        let mut buf2 = vec![0u8; NOISE_MAX_MSG];
        hs_b.read_message(&buf[..n], &mut buf2).unwrap();
        let n = hs_b.write_message(&[], &mut buf2).unwrap();
        let mut buf3 = vec![0u8; NOISE_MAX_MSG];
        hs_a.read_message(&buf2[..n], &mut buf3).unwrap();
        let mut transport_a = hs_a.into_transport_mode().unwrap();
        let mut transport_b = hs_b.into_transport_mode().unwrap();

        // Larger than PLAINTEXT_CHUNK so this exercises the multi-frame path,
        // not just a single small message.
        let big_text = "x".repeat(PLAINTEXT_CHUNK * 2 + 500);
        let payload = SyncPayload {
            reflection: vec![import::ImportReflectionRow {
                created_at: "2026-01-01T00:00:00.000Z".to_string(),
                slot_start_at: "2026-01-01T00:00:00.000Z".to_string(),
                text: big_text.clone(),
                updated_at: Some("2026-01-01T00:00:00.000Z".to_string()),
            }],
            ..Default::default()
        };

        let (mut a, mut b) = tokio::io::duplex(1024 * 1024);
        let send = async { send_encrypted_json(&mut a, &mut transport_a, &payload).await.unwrap() };
        let recv = async { recv_encrypted_json::<SyncPayload, _>(&mut b, &mut transport_b).await.unwrap() };
        let (_, received) = tokio::join!(send, recv);

        assert_eq!(received.reflection.len(), 1);
        assert_eq!(received.reflection[0].text, big_text);
    }
}
