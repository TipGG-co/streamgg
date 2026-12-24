//! Control decks (ADR 0007): physical key decks that run the same actions as hotkeys.
//!
//! This module owns the paired decks and what their keys do. Transports (`stream_deck`, `midi`)
//! only report what they see and hear, through [`found`], [`lost`], [`set_connected`] and
//! [`press`], and follow [`subscribe_lit`] and [`subscribe_notices`] to light keys and to learn
//! about pairing. A deck is never trusted until the user pairs it from the UI.

pub mod midi;
mod store;
pub mod stream_deck;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use crate::services::AppHandle;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use streamgg_engine::{ChangeSet, Engine, OutputState};
use tokio::sync::{broadcast, watch};

use crate::services::db::Store;
use crate::services::engine::EngineService;
use crate::services::error::ServiceError;
use crate::services::hotkeys::{self, HotkeyAction};

pub use store::StoredDeck;

/// How a deck reaches StreamGG.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DeckKind {
    /// A button deck, through the StreamGG plugin in the deck's own app.
    StreamDeck,
    /// A MIDI controller: pads are keys.
    Midi,
}

impl DeckKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::StreamDeck => "streamDeck",
            Self::Midi => "midi",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "streamDeck" => Some(Self::StreamDeck),
            "midi" => Some(Self::Midi),
            _ => None,
        }
    }
}

/// What one key does. Keys are numbered row by row from the top left, starting at 0.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeckKey {
    pub key: u16,
    pub action: HotkeyAction,
    /// Light the key while what it controls is on (live, recording, the scene on air, muted).
    pub light: bool,
    /// Run only after the key is held for a second, so a slip of the finger does nothing.
    pub hold: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeckProfile {
    pub id: u32,
    pub name: String,
    pub keys: Vec<DeckKey>,
}

/// A deck a transport sees that is not paired yet. Names come from the device: untrusted text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FoundDeck {
    pub kind: DeckKind,
    /// The transport's id for the device: a Stream Deck device id or a MIDI port name.
    pub device: String,
    pub name: String,
    /// What the device is, e.g. "Stream Deck MK.2"; shown under the name.
    pub model: String,
    pub columns: u8,
    pub rows: u8,
    /// The transport's connection that reported the device, so a pairing token goes to the one
    /// session the user approved and not to another that claims the same device id. 0 for MIDI.
    #[serde(skip)]
    pub session: u64,
}

/// A paired deck as the UI shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Deck {
    pub id: u32,
    pub kind: DeckKind,
    pub name: String,
    pub model: String,
    pub columns: u8,
    pub rows: u8,
    pub connected: bool,
    pub active_profile: u32,
    pub profiles: Vec<DeckProfile>,
    /// Keys of the active profile that are lit right now.
    pub lit: Vec<u16>,
}

/// Whether a transport can find decks right now, so the UI can say why none show up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum TransportState {
    /// Still starting.
    #[default]
    Starting,
    Ready,
    /// It could not start: the Stream Deck port is taken, or MIDI is not available on this OS.
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Transports {
    pub stream_deck: TransportState,
    pub midi: TransportState,
}

/// Everything the Control decks screen shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DecksState {
    /// Off cuts every deck at once: presses do nothing until it is on again.
    pub enabled: bool,
    pub decks: Vec<Deck>,
    pub found: Vec<FoundDeck>,
    pub transports: Transports,
}

/// Emitted with the whole state after any change: pairing, keys, connection, lit keys.
#[derive(Debug, Clone, Serialize)]
pub struct DecksChanged(pub DecksState);

impl gpui::EventEmitter<DecksChanged> for crate::services::ServiceEvents {}

/// Lit keys per paired deck id.
pub type LitMap = BTreeMap<u32, Vec<u16>>;

/// What the transports need to hear about pairing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeckNotice {
    /// The user paired this device. A Stream Deck plugin keeps `token` and proves it holds it from
    /// now on. Only the transport session `session` (from [`FoundDeck::session`]) may receive it.
    Paired {
        kind: DeckKind,
        device: String,
        session: u64,
        token: Option<String>,
    },
    /// The user removed this device: drop its session and forget its token.
    Removed { kind: DeckKind, device: String },
}

pub const MAX_NAME_LEN: usize = 64;
const MAX_DEVICE_LEN: usize = 256;
const MAX_KEYS: u16 = 128;
const MAX_FOUND: usize = 32;
const HOLD: Duration = Duration::from_secs(1);
const FLASH: Duration = Duration::from_millis(1500);

/// Managed runtime state of the decks.
pub struct Decks {
    runtime: Mutex<Runtime>,
    lit: watch::Sender<LitMap>,
    notices: broadcast::Sender<DeckNotice>,
}

#[derive(Default)]
struct Runtime {
    found: Vec<FoundDeck>,
    connected: HashSet<(DeckKind, String)>,
    transports: Transports,
    lit: LitMap,
    /// Keys held down with "hold for one second": the press that is waiting, by number.
    holding: HashMap<(u32, u16), u64>,
    /// Keys lit by "test this key", by number.
    flashing: HashMap<(u32, u16), u64>,
    next: u64,
    /// The deck whose push-to-talk key is down. Its release must arrive, or be made up for when
    /// the deck goes away, or the microphone stays open.
    talking: Option<(DeckKind, String)>,
}

impl Decks {
    fn runtime(&self) -> MutexGuard<'_, Runtime> {
        // The runtime is plain bookkeeping; a panic elsewhere leaves it usable.
        self.runtime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Called on the UI thread after each engine change set (`services::engine_changed`): keys light
/// with what the engine has now.
pub fn engine_changed(_set: &ChangeSet, cx: &mut gpui::App) {
    if let Some(app) = AppHandle::try_global(cx).cloned() {
        crate::services::handle::spawn_blocking(move || refresh(&app));
    }
}

/// Manages the deck state and starts the transports. Call after `services::db::init`.
pub fn init(app: &AppHandle) {
    manage(app);
    refresh(app);
    stream_deck::start(app);
    midi::start(app);
}

fn manage(app: &AppHandle) {
    let (lit, _) = watch::channel(LitMap::new());
    let (notices, _) = broadcast::channel(16);
    app.manage(Decks {
        runtime: Mutex::new(Runtime::default()),
        lit,
        notices,
    });
}

/// The services the decks need, for a test: the engine on a temporary folder, an in-memory
/// store, push-to-talk and the deck state, but no transports (they would take the real port).
#[cfg(test)]
pub(crate) fn test_app(cx: &mut gpui::TestAppContext, name: &str) -> AppHandle {
    crate::components::testing::start(cx, name);
    cx.update(|cx| {
        let app = AppHandle::global(cx).clone();
        app.manage(EngineService::global(cx).clone());
        app.manage(hotkeys::Talking::default());
        manage(&app);
        app
    })
}

/// The whole state, as `DecksChanged` carries it.
pub fn state(app: &AppHandle) -> Result<DecksState, ServiceError> {
    let store = app.state::<Store>();
    let (enabled, stored) = (store.decks_enabled()?, store.decks()?);
    let decks = app.state::<Decks>();
    let runtime = decks.runtime();
    let decks = stored
        .into_iter()
        .map(|deck| Deck {
            connected: runtime
                .connected
                .contains(&(deck.kind, deck.device.clone())),
            lit: runtime.lit.get(&deck.id).cloned().unwrap_or_default(),
            id: deck.id,
            kind: deck.kind,
            name: deck.name,
            model: deck.model,
            columns: deck.columns,
            rows: deck.rows,
            active_profile: deck.active_profile,
            profiles: deck.profiles,
        })
        .collect();
    Ok(DecksState {
        enabled,
        decks,
        found: runtime.found.clone(),
        transports: runtime.transports,
    })
}

/// Emits the state; a closed WebView has nobody to tell.
pub fn announce(app: &AppHandle) {
    if let Ok(state) = state(app) {
        app.emit(DecksChanged(state));
    }
}

/// Lit keys per deck, for transports that light keys. The current value is ready at once.
pub fn subscribe_lit(app: &AppHandle) -> watch::Receiver<LitMap> {
    app.state::<Decks>().lit.subscribe()
}

pub fn subscribe_notices(app: &AppHandle) -> broadcast::Receiver<DeckNotice> {
    app.state::<Decks>().notices.subscribe()
}

// ---- What transports report ----

pub fn set_transport(app: &AppHandle, kind: DeckKind, transport: TransportState) {
    {
        let decks = app.state::<Decks>();
        let mut runtime = decks.runtime();
        match kind {
            DeckKind::StreamDeck => runtime.transports.stream_deck = transport,
            DeckKind::Midi => runtime.transports.midi = transport,
        }
    }
    announce(app);
}

/// A transport sees a device. A paired one counts as connected; another is offered for pairing.
pub fn found(app: &AppHandle, mut deck: FoundDeck) {
    if deck.device.is_empty() || deck.device.len() > MAX_DEVICE_LEN {
        return;
    }
    deck.name = clip(&deck.name);
    deck.model = clip(&deck.model);
    deck.columns = deck.columns.clamp(1, 16);
    deck.rows = deck.rows.clamp(1, 16);
    let paired = app
        .state::<Store>()
        .deck_for(deck.kind, &deck.device)
        .ok()
        .flatten()
        .is_some();
    {
        let decks = app.state::<Decks>();
        let mut runtime = decks.runtime();
        if paired {
            runtime.connected.insert((deck.kind, deck.device));
        } else if !runtime.found.contains(&deck) {
            runtime
                .found
                .retain(|other| (other.kind, &other.device) != (deck.kind, &deck.device));
            // A flood of fake devices cannot grow the list without end.
            if runtime.found.len() < MAX_FOUND {
                runtime.found.push(deck);
            }
        }
    }
    refresh(app);
    announce(app);
}

/// A transport no longer sees a device.
pub fn lost(app: &AppHandle, kind: DeckKind, device: &str) {
    {
        let decks = app.state::<Decks>();
        let mut runtime = decks.runtime();
        runtime
            .found
            .retain(|other| (other.kind, other.device.as_str()) != (kind, device));
        runtime.connected.remove(&(kind, device.to_owned()));
    }
    release_talk(app, Some((kind, device)));
    announce(app);
}

/// Whether `proof` is HMAC-SHA256 of `nonce` keyed with this device's pairing token, as the
/// plugin computes it (keyed with the token's SHA-256 hex, which is what the store keeps). The
/// token itself never crosses the socket after the first pairing.
pub fn verify_proof(
    app: &AppHandle,
    kind: DeckKind,
    device: &str,
    nonce: &str,
    proof: &str,
) -> bool {
    let stored = app
        .state::<Store>()
        .deck_secret_hash(kind, device)
        .ok()
        .flatten();
    stored.is_some_and(|stored| {
        let expected = hmac_sha256(stored.as_bytes(), nonce.as_bytes());
        constant_time_eq(expected.as_bytes(), proof.as_bytes())
    })
}

/// A key went down or up on a device. Runs the key's action when the device is paired and decks
/// are on. Engine operations may block: call it from a blocking thread, not an async task.
pub fn press(app: &AppHandle, kind: DeckKind, device: &str, key: u16, pressed: bool) {
    let store = app.state::<Store>();
    if !store.decks_enabled().unwrap_or(false) {
        return;
    }
    let Ok(Some(deck)) = store.deck_for(kind, device) else {
        return;
    };
    let Some(binding) = store
        .decks()
        .ok()
        .and_then(|decks| active_key(&decks, deck, key))
    else {
        return;
    };
    if binding.action == HotkeyAction::PushToTalk {
        app.state::<Decks>().runtime().talking = pressed.then(|| (kind, device.to_owned()));
    }
    // Push-to-talk needs the release as it comes; holding it back would make it useless.
    if !binding.hold || binding.action == HotkeyAction::PushToTalk {
        // shortcut: a failed deck action is silent, like a failed hotkey; report it once the UI has a place for it
        let _ = hotkeys::dispatch(app, &binding.action, pressed);
        return;
    }
    let decks = app.state::<Decks>();
    let mut runtime = decks.runtime();
    if !pressed {
        runtime.holding.remove(&(deck, key));
        return;
    }
    runtime.next += 1;
    let number = runtime.next;
    runtime.holding.insert((deck, key), number);
    drop(runtime);
    let app = app.clone();
    crate::services::handle::spawn(async move {
        tokio::time::sleep(HOLD).await;
        let held = {
            let decks = app.state::<Decks>();
            let mut runtime = decks.runtime();
            let still = runtime.holding.get(&(deck, key)) == Some(&number);
            if still {
                runtime.holding.remove(&(deck, key));
            }
            still
        };
        if held {
            let _ = crate::services::handle::spawn_blocking(move || {
                let _ = hotkeys::dispatch(&app, &binding.action, true);
                let _ = hotkeys::dispatch(&app, &binding.action, false);
            })
            .await;
        }
    });
}

/// Whether a paired device is connected right now.
pub fn set_connected(app: &AppHandle, kind: DeckKind, device: &str, connected: bool) {
    {
        let decks = app.state::<Decks>();
        let mut runtime = decks.runtime();
        let id = (kind, device.to_owned());
        if connected {
            runtime.connected.insert(id);
        } else {
            runtime.connected.remove(&id);
        }
    }
    if !connected {
        release_talk(app, Some((kind, device)));
    }
    announce(app);
}

/// Lets go of push-to-talk held on a deck whose release will never come: it disconnected, was
/// removed, or (`None`, any deck) decks were turned off.
fn release_talk(app: &AppHandle, deck: Option<(DeckKind, &str)>) {
    let held = app
        .state::<Decks>()
        .runtime()
        .talking
        .take_if(|(kind, device)| deck.is_none_or(|deck| deck == (*kind, device.as_str())))
        .is_some();
    if held {
        // shortcut: a failed release is silent, like a failed hotkey; report it once the UI has a place for it
        let _ = hotkeys::dispatch(app, &HotkeyAction::PushToTalk, false);
    }
}

// ---- What the UI asks for ----

/// Pairs a deck the transports found. A Stream Deck plugin receives a fresh pairing token.
pub fn add(
    app: &AppHandle,
    kind: DeckKind,
    device: &str,
    profile: &str,
) -> Result<u32, ServiceError> {
    let profile = name(profile)?;
    let found = {
        let decks = app.state::<Decks>();
        let runtime = decks.runtime();
        let found = runtime
            .found
            .iter()
            .find(|found| (found.kind, found.device.as_str()) == (kind, device));
        found
            .cloned()
            .ok_or_else(|| ServiceError::invalid("that deck is no longer there".into()))?
    };
    let token = (kind == DeckKind::StreamDeck).then(new_token).transpose()?;
    let id =
        app.state::<Store>()
            .add_deck(&found, &profile, token.as_deref().map(hash).as_deref())?;
    {
        let decks = app.state::<Decks>();
        let mut runtime = decks.runtime();
        runtime.found.retain(|other| other != &found);
        runtime.connected.insert((kind, device.to_owned()));
    }
    let decks = app.state::<Decks>();
    let _ = decks.notices.send(DeckNotice::Paired {
        kind,
        device: device.to_owned(),
        session: found.session,
        token,
    });
    refresh(app);
    announce(app);
    Ok(id)
}

pub fn remove(app: &AppHandle, deck: u32) -> Result<(), ServiceError> {
    let (kind, device) = app.state::<Store>().remove_deck(deck)?;
    {
        let decks = app.state::<Decks>();
        let mut runtime = decks.runtime();
        runtime.connected.remove(&(kind, device.clone()));
        runtime.holding.retain(|(id, _), _| *id != deck);
        runtime.flashing.retain(|(id, _), _| *id != deck);
    }
    release_talk(app, Some((kind, &device)));
    let _ = app
        .state::<Decks>()
        .notices
        .send(DeckNotice::Removed { kind, device });
    refresh(app);
    announce(app);
    Ok(())
}

pub fn add_profile(app: &AppHandle, deck: u32, profile: &str) -> Result<u32, ServiceError> {
    let id = app
        .state::<Store>()
        .add_deck_profile(deck, &name(profile)?)?;
    announce(app);
    Ok(id)
}

pub fn set_active_profile(app: &AppHandle, deck: u32, profile: u32) -> Result<(), ServiceError> {
    app.state::<Store>()
        .set_active_deck_profile(deck, profile)?;
    refresh(app);
    announce(app);
    Ok(())
}

pub fn set_key(app: &AppHandle, profile: u32, key: DeckKey) -> Result<(), ServiceError> {
    let store = app.state::<Store>();
    if key.key >= store.deck_profile_size(profile)?.min(MAX_KEYS) || !hotkeys::in_range(&key.action)
    {
        return Err(ServiceError::invalid("key or action out of range".into()));
    }
    store.set_deck_key(profile, &key)?;
    refresh(app);
    announce(app);
    Ok(())
}

pub fn clear_key(app: &AppHandle, profile: u32, key: u16) -> Result<(), ServiceError> {
    app.state::<Store>().clear_deck_key(profile, key)?;
    refresh(app);
    announce(app);
    Ok(())
}

pub fn set_enabled(app: &AppHandle, enabled: bool) -> Result<(), ServiceError> {
    app.state::<Store>().set_decks_enabled(enabled)?;
    if !enabled {
        app.state::<Decks>().runtime().holding.clear();
        // Presses, releases included, are ignored from now on.
        release_talk(app, None);
    }
    announce(app);
    Ok(())
}

/// Lights one key on the device for a moment, so the user can see which physical key it is.
pub fn test_key(app: &AppHandle, deck: u32, key: u16) -> Result<(), ServiceError> {
    let decks = app.state::<Store>().decks()?;
    let found = decks.iter().find(|found| found.id == deck);
    let size = found.map(|deck| u16::from(deck.columns) * u16::from(deck.rows));
    if size.is_none_or(|size| key >= size) {
        return Err(ServiceError::invalid("no such key".into()));
    }
    let number = {
        let decks = app.state::<Decks>();
        let mut runtime = decks.runtime();
        runtime.next += 1;
        let number = runtime.next;
        runtime.flashing.insert((deck, key), number);
        number
    };
    refresh(app);
    let app = app.clone();
    crate::services::handle::spawn(async move {
        tokio::time::sleep(FLASH).await;
        let ended = {
            let decks = app.state::<Decks>();
            let mut runtime = decks.runtime();
            let ended = runtime.flashing.get(&(deck, key)) == Some(&number);
            if ended {
                runtime.flashing.remove(&(deck, key));
            }
            ended
        };
        if ended {
            let _ = crate::services::handle::spawn_blocking(move || refresh(&app)).await;
        }
    });
    Ok(())
}

// ---- Lit keys ----

/// Recomputes the lit keys after anything they depend on changed (the engine, a key, a profile)
/// and tells the transports and the UI when they differ. Safe to call before `init`.
pub fn refresh(app: &AppHandle) {
    let (Some(decks), Some(store)) = (app.try_state::<Decks>(), app.try_state::<Store>()) else {
        return;
    };
    let Ok(stored) = store.decks() else { return };
    let on_air = app
        .try_state::<EngineService>()
        .and_then(|engine| engine.with(|engine| Ok(OnAir::of(engine))).ok())
        .unwrap_or_default();
    let changed = {
        let mut runtime = decks.runtime();
        let mut lit = LitMap::new();
        for deck in &stored {
            let keys = active_profile(deck).map_or(&[][..], |profile| &profile.keys);
            let mut on = lit_keys(keys, &on_air);
            on.extend(
                runtime
                    .flashing
                    .keys()
                    .filter(|(id, _)| *id == deck.id)
                    .map(|(_, key)| *key),
            );
            on.sort_unstable();
            on.dedup();
            lit.insert(deck.id, on);
        }
        let changed = runtime.lit != lit;
        if changed {
            runtime.lit = lit.clone();
            decks.lit.send_replace(lit);
        }
        changed
    };
    if changed {
        announce(app);
    }
}

/// What a lit key can show, read from the engine.
#[derive(Debug, Default, PartialEq, Eq)]
struct OnAir {
    streaming: bool,
    recording: bool,
    /// Uuids of the scene on air and the one in preview (studio mode).
    scenes: HashSet<String>,
    /// Uuids of muted mixer channels.
    muted: HashSet<String>,
    /// Uuids of sources visible in the scene on air.
    shown: HashSet<String>,
}

impl OnAir {
    fn of(engine: &Engine) -> Self {
        let snapshot = engine.snapshot();
        let studio = &snapshot.studio;
        let scene_uuid = |id| {
            snapshot
                .scenes
                .iter()
                .find(|scene| scene.id == id)
                .map(|scene| scene.uuid.clone())
        };
        let mut scenes: HashSet<String> = scene_uuid(studio.program_scene).into_iter().collect();
        scenes.extend(studio.preview_scene.and_then(scene_uuid));
        let on_air = snapshot
            .scenes
            .iter()
            .find(|scene| scene.id == studio.program_scene);
        let visible: HashSet<_> = on_air
            .map(|scene| {
                scene
                    .items
                    .iter()
                    .filter(|item| item.horizontal.visible)
                    .map(|item| item.source)
                    .collect()
            })
            .unwrap_or_default();
        Self {
            streaming: snapshot.outputs.stream != OutputState::Idle,
            recording: snapshot.outputs.recording != OutputState::Idle,
            scenes,
            muted: snapshot
                .sources
                .iter()
                .filter(|source| source.audio.is_some_and(|audio| audio.muted))
                .map(|source| source.uuid.clone())
                .collect(),
            shown: snapshot
                .sources
                .iter()
                .filter(|source| visible.contains(&source.id))
                .map(|source| source.uuid.clone())
                .collect(),
        }
    }
}

/// The keys with "light while it's on" whose action is on right now.
fn lit_keys(keys: &[DeckKey], on_air: &OnAir) -> Vec<u16> {
    let on = |action: &HotkeyAction| match action {
        HotkeyAction::ToggleStream => on_air.streaming,
        HotkeyAction::ToggleRecording => on_air.recording,
        HotkeyAction::SwitchScene { scene } => on_air.scenes.contains(scene),
        HotkeyAction::ToggleMute { channel } => on_air.muted.contains(channel),
        HotkeyAction::ToggleSource { source } => on_air.shown.contains(source),
        _ => false,
    };
    keys.iter()
        .filter(|key| key.light && on(&key.action))
        .map(|key| key.key)
        .collect()
}

fn active_profile(deck: &StoredDeck) -> Option<&DeckProfile> {
    deck.profiles
        .iter()
        .find(|profile| profile.id == deck.active_profile)
}

fn active_key(decks: &[StoredDeck], deck: u32, key: u16) -> Option<DeckKey> {
    let deck = decks.iter().find(|found| found.id == deck)?;
    active_profile(deck)?
        .keys
        .iter()
        .find(|found| found.key == key)
        .cloned()
}

// ---- Helpers ----

/// A profile name from the UI: trimmed, not empty, not too long.
fn name(text: &str) -> Result<String, ServiceError> {
    let text = text.trim();
    if text.is_empty() || text.chars().count() > MAX_NAME_LEN {
        return Err(ServiceError::invalid(
            "a name needs 1 to 64 characters".into(),
        ));
    }
    Ok(text.to_owned())
}

/// A device-supplied name, cut to a length the UI can show. Control characters are dropped.
fn clip(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .take(MAX_NAME_LEN)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// A 256-bit random pairing token, hex encoded.
fn new_token() -> Result<String, ServiceError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|error| ServiceError::internal(error.to_string()))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn hash(token: &str) -> String {
    hex(&Sha256::digest(token.as_bytes()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// HMAC-SHA256 (RFC 2104), hex encoded. Built on `sha2`, which the app already has.
fn hmac_sha256(key: &[u8], message: &[u8]) -> String {
    const BLOCK: usize = 64;
    let mut block = [0u8; BLOCK];
    if key.len() > BLOCK {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let pad = |byte: u8| block.map(|k| k ^ byte);
    let inner = Sha256::new()
        .chain_update(pad(0x36))
        .chain_update(message)
        .finalize();
    hex(&Sha256::new()
        .chain_update(pad(0x5c))
        .chain_update(inner)
        .finalize())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(key: u16, action: HotkeyAction, light: bool) -> DeckKey {
        DeckKey {
            key,
            action,
            light,
            hold: false,
        }
    }

    #[test]
    fn lights_only_keys_that_ask_and_whose_action_is_on() {
        let on_air = OnAir {
            streaming: true,
            recording: false,
            scenes: ["game".to_string()].into(),
            muted: ["mic".to_string()].into(),
            shown: ["cam".to_string()].into(),
        };
        let keys = [
            key(0, HotkeyAction::ToggleStream, true),
            key(1, HotkeyAction::ToggleRecording, true),
            key(
                2,
                HotkeyAction::SwitchScene {
                    scene: "game".into(),
                },
                true,
            ),
            key(
                3,
                HotkeyAction::SwitchScene {
                    scene: "chat".into(),
                },
                true,
            ),
            key(
                4,
                HotkeyAction::ToggleMute {
                    channel: "mic".into(),
                },
                true,
            ),
            key(
                5,
                HotkeyAction::ToggleSource {
                    source: "cam".into(),
                },
                true,
            ),
            key(6, HotkeyAction::ToggleStream, false),
            key(7, HotkeyAction::SaveClip, true),
        ];
        assert_eq!(lit_keys(&keys, &on_air), [0, 2, 4, 5]);
    }

    #[test]
    fn tokens_are_random_and_compared_by_hash() {
        let (a, b) = (new_token().unwrap(), new_token().unwrap());
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
        assert!(constant_time_eq(hash(&a).as_bytes(), hash(&a).as_bytes()));
        assert!(!constant_time_eq(hash(&a).as_bytes(), hash(&b).as_bytes()));
        assert!(!constant_time_eq(b"ab", b"abc"));
    }

    #[test]
    fn hmac_matches_rfc_4231() {
        // Test cases 2 (short key) and 6 (key longer than a block).
        assert_eq!(
            hmac_sha256(b"Jefe", b"what do ya want for nothing?"),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        assert_eq!(
            hmac_sha256(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            ),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[gpui::test]
    fn a_deck_that_goes_away_lets_go_of_push_to_talk(cx: &mut gpui::TestAppContext) {
        use streamgg_engine::{NewSource, Settings, SourceKind};

        let app = test_app(cx, "decks-push-to-talk");
        let baseline = crate::services::handle::copies(&app);
        let engine = app.state::<EngineService>();
        let mic = engine
            .with(|engine| {
                let mic = engine.create_source(
                    None,
                    NewSource {
                        kind: SourceKind::AudioInput,
                        name: "Mic".into(),
                        settings: Settings::new(),
                        tipgg_widget: None,
                    },
                )?;
                engine.set_muted(mic, true)?;
                Ok(mic)
            })
            .unwrap();
        let muted = || {
            engine
                .with(|engine| Ok(engine.sources().iter().find(|s| s.id == mic).unwrap().audio))
                .unwrap()
                .unwrap()
                .muted
        };
        let pair = || {
            let store = app.state::<Store>();
            let found = FoundDeck {
                kind: DeckKind::Midi,
                device: "Pads".into(),
                name: "Pads".into(),
                model: String::new(),
                columns: 4,
                rows: 4,
                session: 0,
            };
            let deck = store.add_deck(&found, "Main", None).unwrap();
            let profile = store.decks().unwrap()[0].active_profile;
            store
                .set_deck_key(profile, &key(0, HotkeyAction::PushToTalk, false))
                .unwrap();
            deck
        };
        let deck = pair();
        let hold = || {
            press(&app, DeckKind::Midi, "Pads", 0, true);
            assert!(!muted(), "the key held opens the microphone");
        };

        // The key comes up as it should.
        hold();
        press(&app, DeckKind::Midi, "Pads", 0, false);
        assert!(muted());

        // Another deck going away leaves it open.
        hold();
        lost(&app, DeckKind::Midi, "Other");
        set_connected(&app, DeckKind::Midi, "Other", false);
        assert!(!muted());
        // This one's port vanishes.
        lost(&app, DeckKind::Midi, "Pads");
        assert!(muted());

        // A paired Stream Deck session closes.
        hold();
        set_connected(&app, DeckKind::Midi, "Pads", false);
        assert!(muted());

        // Decks are turned off, after which its release would be ignored.
        hold();
        set_enabled(&app, false).unwrap();
        assert!(muted());
        set_enabled(&app, true).unwrap();

        // The deck is removed.
        hold();
        remove(&app, deck).unwrap();
        assert!(muted());
        assert!(app.state::<Decks>().runtime().talking.is_none());
        // Each mute above starts a deck refresh on the runtime once its change is delivered, and
        // that refresh holds the app.
        cx.run_until_parked();
        crate::services::handle::settle(&app, baseline);
    }

    #[test]
    fn device_names_are_cut_and_cleaned() {
        assert_eq!(clip("  Deck\u{0}\n XL  "), "Deck XL");
        assert_eq!(clip(&"x".repeat(200)).len(), MAX_NAME_LEN);
        assert!(name("   ").is_err());
        assert_eq!(name(" Gameplay ").unwrap(), "Gameplay");
    }
}
