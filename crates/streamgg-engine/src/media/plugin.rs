//! VST3 plugins on a channel, each in a process of its own.
//!
//! A plugin is other people's native code. It runs in a **host process**, so one that crashes or
//! hangs takes only its own effect with it: the channel goes on without it and the stream never
//! notices. The host is this same program started with [`HOST_ARGUMENT`] (`host`), so there is
//! nothing more to package or sign.
//!
//! ```text
//! audio thread ─ Insert ─► queue ─► writer thread ─► stdin  ─► host: reader ─► audio thread ─► plugin
//! audio thread ◄─ Insert ◄─ queue ◄─ reader thread ◄─ stdout ◄──────────────────────┘
//! ```
//!
//! - [`Plugin`] is one filter's plugin: its file, its settings and the host that runs, if any. The
//!   engine keeps one per filter ([`Plugins`]).
//! - [`Host`] is a running host process. It lives while someone holds it: the channel's
//!   [`Insert`] while the channel sounds, and the engine while the plugin's window is open. Nothing
//!   runs for a filter that is off or a channel that does not sound.
//! - [`Insert`] is the plugin as a filter of the mixer. The plugin has the length of one block to
//!   answer, so it always gives back the block **before** the one that goes in (21 ms); the audio
//!   thread never waits for a plugin that keeps up, and gives one that does not [`PATIENCE`] once.
//!
//! **Which files load.** A scene collection can come from someone else, and loading a plugin runs
//! it. Only a `.vst3` inside one of the user's plugin folders (Settings › Audio) is ever loaded
//! ([`allowed`]).

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::audio::{BLOCK_FRAMES, BLOCK_SAMPLES};
use super::platform::render_thread_started;
use crate::{Filter, FilterId, PluginClass, PluginFailure, PluginFile, PluginStatus};

pub(crate) mod host;
#[cfg(target_os = "macos")]
#[path = "plugin/mac.rs"]
mod os;
#[cfg(windows)]
#[path = "plugin/win.rs"]
mod os;
mod vst;

/// Starts this program as a plugin's host instead of as the app.
pub(crate) const HOST_ARGUMENT: &str = "--plugin-host";

/// Where a filter's settings name the plugin's file, the plugin in it and what the plugin saved.
const PATH_KEY: &str = "plugin_path";
const CLASS_KEY: &str = "class_id";
const STATE_KEY: &str = "state";

/// The most a plugin may save. The collection is one JSON file of at most 32 MB.
const MAX_STATE: usize = 2 * 1024 * 1024;

/// How long the audio thread waits for a plugin that is late, once: after that the channel is
/// heard without it until it has caught up. Half a block.
const PATIENCE: Duration = Duration::from_millis(10);
/// Blocks in a row a plugin may miss (10 s; loading a preset can take a while) before it counts
/// as hung and its host is ended.
const HUNG_AFTER: u32 = 470;
/// Blocks on their way to a host at most.
const QUEUE: usize = 4;
/// How long a host that is no longer needed may take to end by itself.
const FAREWELL: Duration = Duration::from_secs(3);
/// How long looking into a plugin's file may take.
const INSPECTION: Duration = Duration::from_secs(30);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---------------------------------------------------------------------------------------------
// The protocol
// ---------------------------------------------------------------------------------------------

/// One block on its way to a plugin or back, with its number.
pub(super) struct Block {
    pub number: u64,
    pub samples: [f32; BLOCK_SAMPLES],
}

const BLOCK_BYTES: usize = 8 + BLOCK_SAMPLES * 4;

/// The first frame a host gets: the plugin to run.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Load {
    pub path: PathBuf,
    pub class: Option<String>,
    pub state: State,
}

/// What a plugin saved: its processor's part and its editor's part, as the plugin wrote them.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct State {
    pub component: Vec<u8>,
    pub controller: Vec<u8>,
}

impl State {
    fn len(&self) -> usize {
        self.component.len() + self.controller.len()
    }

    /// As a filter's settings hold it: both parts in hexadecimal, a dot between them.
    // shortcut: twice the size of the bytes, where base64 is a third more; states are a few KB.
    fn to_setting(&self) -> String {
        format!("{}.{}", hex(&self.component), hex(&self.controller))
    }

    /// Anything that is not a state is an empty one: the plugin then starts at its defaults.
    fn from_setting(setting: Option<&Value>) -> Self {
        let parts = setting.and_then(Value::as_str);
        let parts = parts.and_then(|text| text.split_once('.'));
        let state = parts.and_then(|(component, controller)| {
            Some(Self {
                component: unhex(component)?,
                controller: unhex(controller)?,
            })
        });
        state.filter(|s| s.len() <= MAX_STATE).unwrap_or_default()
    }
}

pub(super) fn hex(bytes: &[u8]) -> String {
    let digits = b"0123456789abcdef";
    let pair = |byte: &u8| [byte >> 4, byte & 15].map(|digit| digits[usize::from(digit)] as char);
    bytes.iter().flat_map(pair).collect()
}

pub(super) fn unhex(text: &str) -> Option<Vec<u8>> {
    let digits: Option<Vec<u32>> = text.chars().map(|digit| digit.to_digit(16)).collect();
    let (pairs, rest) = digits.as_deref()?.as_chunks::<2>();
    let bytes = pairs.iter().map(|[high, low]| (high << 4 | low) as u8);
    rest.is_empty().then(|| bytes.collect())
}

/// What the engine tells a host. A block is not boxed: the mixer allocates nothing.
#[allow(clippy::large_enum_variant)]
pub(super) enum ToHost {
    Load(Load),
    Block(Block),
    ShowEditor(Editor),
    /// Answer with the plugins in this file ([`FromHost::Classes`]) and end.
    Inspect(PathBuf),
}

/// How a plugin's window opens.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Editor {
    pub title: String,
    /// Settings › General › Hide StreamGG from captures.
    pub hidden_from_capture: bool,
}

/// What a host tells the engine.
#[allow(clippy::large_enum_variant)]
pub(super) enum FromHost {
    /// The plugin is loaded and takes blocks.
    Ready,
    Block(Block),
    State(State),
    EditorClosed,
    /// The plugin has no window to show.
    NoEditor,
    Classes(Vec<PluginClass>),
    /// It cannot run, and the host ends.
    Failed(PluginFailure),
}

/// The largest frame: a state in JSON, which writes a byte in up to four characters.
const MAX_FRAME: usize = 5 * MAX_STATE;

/// A frame is a tag, the length of its body and the body: JSON, or a block's raw bytes.
fn write_frame(to: &mut impl Write, tag: u8, body: &[u8]) -> io::Result<()> {
    let length = u32::try_from(body.len()).map_err(io::Error::other)?;
    let mut head = [tag, 0, 0, 0, 0];
    head[1..].copy_from_slice(&length.to_le_bytes());
    to.write_all(&head)?;
    to.write_all(body)?;
    to.flush()
}

/// Reads a frame into `body`. The other side is not trusted with this side's memory.
fn read_frame(from: &mut impl Read, body: &mut Vec<u8>) -> io::Result<u8> {
    let mut head = [0; 5];
    from.read_exact(&mut head)?;
    let [tag, length @ ..] = head;
    let length = u32::from_le_bytes(length) as usize;
    if length > MAX_FRAME {
        return Err(io::Error::other("a frame that is too long"));
    }
    body.resize(length, 0);
    from.read_exact(body)?;
    Ok(tag)
}

fn write_block(to: &mut impl Write, tag: u8, block: &Block) -> io::Result<()> {
    let mut body = [0; BLOCK_BYTES];
    let (number, samples) = body.split_at_mut(8);
    number.copy_from_slice(&block.number.to_le_bytes());
    for (bytes, sample) in samples
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(&block.samples)
    {
        *bytes = sample.to_le_bytes();
    }
    write_frame(to, tag, &body)
}

fn read_block(body: &[u8]) -> io::Result<Block> {
    let wrong = || io::Error::other("a block of the wrong size");
    let (number, samples) = body.split_first_chunk::<8>().ok_or_else(wrong)?;
    let samples = samples.as_chunks::<4>().0;
    let samples: &[[u8; 4]; BLOCK_SAMPLES] = samples.try_into().map_err(|_| wrong())?;
    Ok(Block {
        number: u64::from_le_bytes(*number),
        samples: samples.map(f32::from_le_bytes),
    })
}

fn json(value: &impl Serialize) -> io::Result<Vec<u8>> {
    serde_json::to_vec(value).map_err(io::Error::other)
}

fn parsed<'a, T: Deserialize<'a>>(body: &'a [u8]) -> io::Result<T> {
    serde_json::from_slice(body).map_err(io::Error::other)
}

impl ToHost {
    fn write(&self, to: &mut impl Write) -> io::Result<()> {
        match self {
            Self::Load(load) => write_frame(to, 1, &json(load)?),
            Self::Block(block) => write_block(to, 2, block),
            Self::ShowEditor(editor) => write_frame(to, 3, &json(editor)?),
            Self::Inspect(path) => write_frame(to, 4, &json(path)?),
        }
    }

    pub(super) fn read(from: &mut impl Read, body: &mut Vec<u8>) -> io::Result<Self> {
        Ok(match read_frame(from, body)? {
            1 => Self::Load(parsed(body)?),
            2 => Self::Block(read_block(body)?),
            3 => Self::ShowEditor(parsed(body)?),
            4 => Self::Inspect(parsed(body)?),
            _ => return Err(io::Error::other("an unknown frame")),
        })
    }
}

impl FromHost {
    pub(super) fn write(&self, to: &mut impl Write) -> io::Result<()> {
        match self {
            Self::Ready => write_frame(to, 1, &[]),
            Self::Block(block) => write_block(to, 2, block),
            Self::State(state) => write_frame(to, 3, &json(state)?),
            Self::EditorClosed => write_frame(to, 4, &[]),
            Self::NoEditor => write_frame(to, 5, &[]),
            Self::Classes(classes) => write_frame(to, 6, &json(classes)?),
            Self::Failed(failure) => write_frame(to, 7, &json(failure)?),
        }
    }

    fn read(from: &mut impl Read, body: &mut Vec<u8>) -> io::Result<Self> {
        Ok(match read_frame(from, body)? {
            1 => Self::Ready,
            2 => Self::Block(read_block(body)?),
            3 => Self::State(parsed(body)?),
            4 => Self::EditorClosed,
            5 => Self::NoEditor,
            6 => Self::Classes(parsed(body)?),
            7 => Self::Failed(parsed(body)?),
            _ => return Err(io::Error::other("an unknown frame")),
        })
    }
}

// ---------------------------------------------------------------------------------------------
// A filter's plugin
// ---------------------------------------------------------------------------------------------

/// The plugin of one filter. The mixer's spec names it, so two are equal only when they are the
/// same one: a new one (another file, a restart) makes the channel start a new host.
#[derive(Debug)]
pub(crate) struct Plugin {
    path: PathBuf,
    class: Option<String>,
    /// Why it never starts: its file is not one that may be loaded.
    refused: Option<PluginFailure>,
    /// What it saved last, and whether the engine has not taken that yet.
    state: Mutex<(State, bool)>,
    /// The host that runs, if any.
    host: Mutex<Weak<Host>>,
}

impl PartialEq for Plugin {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl Plugin {
    fn new(filter: &Filter, folders: &[PathBuf]) -> Self {
        let text = |key| filter.settings.get(key).and_then(Value::as_str);
        let path = PathBuf::from(text(PATH_KEY).unwrap_or_default());
        let refused = if !allowed(&path, folders) {
            Some(PluginFailure::OutsideFolders)
        } else if !path.exists() {
            Some(PluginFailure::NotFound)
        } else {
            None
        };
        Self {
            path,
            class: text(CLASS_KEY).map(str::to_owned),
            refused,
            state: Mutex::new((State::from_setting(filter.settings.get(STATE_KEY)), false)),
            host: Mutex::default(),
        }
    }

    /// Whether it still is what `filter` names.
    fn is_of(&self, filter: &Filter) -> bool {
        let text = |key| filter.settings.get(key).and_then(Value::as_str);
        text(PATH_KEY).map(Path::new) == Some(&self.path)
            && text(CLASS_KEY) == self.class.as_deref()
    }

    /// The running host, or a new one. Starting one takes no time here: the process starts on a
    /// thread of its own. `None` for a plugin that is refused.
    fn host(self: &Arc<Self>) -> Option<Arc<Host>> {
        if self.refused.is_some() {
            return None;
        }
        let mut running = lock(&self.host);
        if let Some(host) = running.upgrade() {
            return Some(host);
        }
        let host = Host::start(Arc::clone(self));
        *running = Arc::downgrade(&host);
        Some(host)
    }

    /// What to show for it; `None` while it does not run.
    fn status(&self) -> Option<PluginStatus> {
        if let Some(failure) = &self.refused {
            return Some(PluginStatus::Failed(failure.clone()));
        }
        let host = lock(&self.host).upgrade()?;
        Some(lock(&host.link.status).clone())
    }
}

/// Whether the plugin at `path` may be loaded: a `.vst3` inside one of the user's `folders`,
/// named without a way out of it. A link the user put in the folder is the user's own.
fn allowed(path: &Path, folders: &[PathBuf]) -> bool {
    is_vst3(path)
        && !path.components().any(|part| part == Component::ParentDir)
        && folders.iter().any(|folder| path.starts_with(folder))
}

fn is_vst3(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("vst3"))
}

/// The plugins of the engine's filters. Behind a `RefCell`, as what the mixer does is worked out
/// from a shared engine.
#[derive(Default)]
pub(crate) struct Plugins {
    folders: Vec<PathBuf>,
    known: RefCell<HashMap<FilterId, Arc<Plugin>>>,
    /// The hosts whose plugin shows its window, which keeps them running.
    editors: HashMap<FilterId, Arc<Host>>,
}

impl Plugins {
    /// The folders plugins are loaded from. What was refused or loaded is looked at again.
    /// Returns whether they are others than before.
    pub(crate) fn set_folders(&mut self, folders: Vec<PathBuf>) -> bool {
        let changed = folders != self.folders;
        if changed {
            self.folders = folders;
            self.known.take();
            self.editors.clear();
        }
        changed
    }

    /// The plugin of `filter`, the same one until the filter names another.
    pub(crate) fn of(&self, filter: &Filter) -> Arc<Plugin> {
        let mut known = self.known.borrow_mut();
        let plugin = known.get(&filter.id).filter(|plugin| plugin.is_of(filter));
        let plugin = plugin.cloned();
        plugin.unwrap_or_else(|| {
            let plugin = Arc::new(Plugin::new(filter, &self.folders));
            known.insert(filter.id, Arc::clone(&plugin));
            plugin
        })
    }

    /// Forgets the plugin of a filter, so that it starts again from what the filter's settings
    /// say.
    pub(crate) fn forget(&mut self, filter: FilterId) {
        self.known.borrow_mut().remove(&filter);
        self.editors.remove(&filter);
    }

    pub(crate) fn close_editors(&mut self) {
        self.editors.clear();
    }

    /// Opens the window of `filter`'s plugin, or brings it forward.
    pub(crate) fn show_editor(
        &mut self,
        filter: &Filter,
        hidden_from_capture: bool,
    ) -> Result<(), String> {
        let host = self.of(filter).host();
        let host = host.ok_or("the plugin cannot be loaded")?;
        let editor = Editor {
            title: filter.name.clone(),
            hidden_from_capture,
        };
        host.link.editor.store(true, Ordering::Relaxed);
        let sent = host.commands.try_send(ToHost::ShowEditor(editor));
        sent.map_err(|_| "the plugin does not answer")?;
        self.editors.insert(filter.id, host);
        Ok(())
    }

    /// What changed since the last call for each of `filters`: its status, when it is not what
    /// the filter says, and the setting that holds its state, when the plugin saved. Lets go of
    /// the plugins of filters that are gone and of windows that were closed.
    pub(crate) fn changes(&mut self, filters: &[&Filter]) -> Vec<PluginChange> {
        self.editors.retain(|id, host| {
            filters.iter().any(|filter| filter.id == *id)
                && host.link.editor.load(Ordering::Relaxed)
        });
        let mut known = self.known.borrow_mut();
        known.retain(|id, _| filters.iter().any(|filter| filter.id == *id));
        let changes = filters.iter().filter_map(|filter| {
            let plugin = known.get(&filter.id);
            let status = plugin.and_then(|plugin| plugin.status());
            let saved = plugin.and_then(|plugin| {
                let mut state = lock(&plugin.state);
                std::mem::take(&mut state.1).then(|| state.0.to_setting())
            });
            (saved.is_some() || status != filter.plugin).then(|| PluginChange {
                filter: filter.id,
                status,
                state: saved.map(|state| (STATE_KEY, state)),
            })
        });
        changes.collect()
    }
}

pub(crate) struct PluginChange {
    pub filter: FilterId,
    pub status: Option<PluginStatus>,
    /// The settings key and its new value.
    pub state: Option<(&'static str, String)>,
}

// ---------------------------------------------------------------------------------------------
// A host process
// ---------------------------------------------------------------------------------------------

/// What a host's threads share with who uses it.
#[derive(Debug)]
struct Link {
    status: Mutex<PluginStatus>,
    /// The plugin takes blocks.
    ready: AtomicBool,
    /// Its window is open, or about to.
    editor: AtomicBool,
    /// Nobody needs the host any more, so its end is no crash.
    closing: AtomicBool,
    /// Where the blocks that come back go: the channel's [`Insert`].
    returned: Mutex<Option<SyncSender<Block>>>,
    child: Mutex<Option<Child>>,
}

impl Link {
    /// Ends the host for `failure`. The first reason stays.
    fn fail(&self, failure: PluginFailure) {
        self.ready.store(false, Ordering::Relaxed);
        self.editor.store(false, Ordering::Relaxed);
        let mut status = lock(&self.status);
        if !matches!(*status, PluginStatus::Failed(_)) {
            if !self.closing.load(Ordering::Relaxed) {
                log::warn!("a plugin is bypassed: {failure:?}");
            }
            *status = PluginStatus::Failed(failure);
        }
        drop(status);
        self.kill();
    }

    fn kill(&self) {
        if let Some(child) = &mut *lock(&self.child) {
            let _ = child.kill();
        }
    }
}

#[derive(Debug)]
pub(crate) struct Host {
    commands: SyncSender<ToHost>,
    link: Arc<Link>,
}

impl std::fmt::Debug for ToHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ToHost")
    }
}

impl std::fmt::Debug for Block {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Block({})", self.number)
    }
}

/// Starts a host process. What it prints goes nowhere: a plugin's chatter is not ours to log.
fn spawn() -> io::Result<(Child, ChildStdin, ChildStdout)> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg(HOST_ARGUMENT)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: a debug build is a console program.
        command.creation_flags(0x0800_0000);
    }
    let mut child = command.spawn()?;
    let pipes = child.stdin.take().zip(child.stdout.take());
    let (to, from) = pipes.ok_or_else(|| io::Error::other("no pipes"))?;
    Ok((child, to, from))
}

impl Host {
    /// Starts the host of `plugin` on a thread of its own and returns at once.
    fn start(plugin: Arc<Plugin>) -> Arc<Self> {
        let (commands, inbox) = mpsc::sync_channel(QUEUE);
        let link = Arc::new(Link {
            status: Mutex::new(PluginStatus::Loading),
            ready: AtomicBool::new(false),
            editor: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            returned: Mutex::default(),
            child: Mutex::default(),
        });
        let shared = Arc::clone(&link);
        let writer = std::thread::Builder::new().name("plugin-writer".into());
        if let Err(error) = writer.spawn(move || Self::write(&plugin, &shared, &inbox)) {
            link.fail(PluginFailure::Unusable(error.to_string()));
        }
        Arc::new(Self { commands, link })
    }

    /// The writer thread: starts the process, then hands it what is asked for until nobody needs
    /// it any more. Its end closes the host's input, which is what ends the host.
    fn write(plugin: &Arc<Plugin>, link: &Arc<Link>, inbox: &Receiver<ToHost>) {
        let (child, mut to, from) = match spawn() {
            Ok(started) => started,
            Err(error) => return link.fail(PluginFailure::Unusable(error.to_string())),
        };
        // The threads between the mixer and a host pass on what the mixer waits for.
        render_thread_started();
        *lock(&link.child) = Some(child);
        let reader = std::thread::Builder::new().name("plugin-reader".into());
        let (saver, shared) = (Arc::clone(plugin), Arc::clone(link));
        if let Err(error) = reader.spawn(move || Self::read(&saver, &shared, from)) {
            return link.fail(PluginFailure::Unusable(error.to_string()));
        }
        let load = ToHost::Load(Load {
            path: plugin.path.clone(),
            class: plugin.class.clone(),
            state: lock(&plugin.state).0.clone(),
        });
        // A pipe that breaks is a host that ended; the reader says so.
        if load.write(&mut to).is_ok() {
            for command in inbox {
                if command.write(&mut to).is_err() {
                    break;
                }
            }
        }
    }

    /// The reader thread: takes what the host says until it ends.
    fn read(plugin: &Plugin, link: &Link, mut from: ChildStdout) {
        render_thread_started();
        let mut body = Vec::new();
        while let Ok(said) = FromHost::read(&mut from, &mut body) {
            match said {
                FromHost::Ready => {
                    *lock(&link.status) = PluginStatus::Running { editor: true };
                    link.ready.store(true, Ordering::Release);
                }
                FromHost::Block(block) => {
                    if let Some(returned) = &*lock(&link.returned) {
                        // Full only when the channel stopped taking them.
                        let _ = returned.try_send(block);
                    }
                }
                FromHost::State(state) if state.len() > MAX_STATE => {
                    log::warn!("a plugin's settings are over 2 MB and are not kept");
                }
                FromHost::State(state) => *lock(&plugin.state) = (state, true),
                FromHost::EditorClosed => link.editor.store(false, Ordering::Relaxed),
                FromHost::NoEditor => {
                    link.editor.store(false, Ordering::Relaxed);
                    *lock(&link.status) = PluginStatus::Running { editor: false };
                }
                FromHost::Failed(failure) => link.fail(failure),
                FromHost::Classes(_) => {}
            }
        }
        // It ended, or it no longer speaks the protocol. Reaped here either way.
        link.fail(PluginFailure::Crashed);
        let child = lock(&link.child).take();
        let _ = child.map(|mut child| child.wait());
    }
}

impl Drop for Host {
    /// Its input closes with `commands`, and the host saves and ends. One that does not is ended.
    /// Never waits: the audio thread may be the one that lets go.
    fn drop(&mut self) {
        self.link.closing.store(true, Ordering::Relaxed);
        let link = Arc::clone(&self.link);
        let ended = move || {
            let deadline = Instant::now() + FAREWELL;
            while Instant::now() < deadline {
                if matches!(*lock(&link.status), PluginStatus::Failed(_)) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            link.kill();
        };
        let reaper = std::thread::Builder::new().name("plugin-reaper".into());
        if reaper.spawn(ended).is_err() {
            self.link.kill();
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The plugin in a channel
// ---------------------------------------------------------------------------------------------

/// A plugin as a filter of the mixer: see the module's documentation.
#[derive(Debug)]
pub(crate) struct Insert {
    plugin: Arc<Plugin>,
    host: Option<Arc<Host>>,
    returned: Receiver<Block>,
    /// The number of the block that went in last, and whether it went to the plugin.
    number: u64,
    sent: bool,
    /// The block before the one that goes in, as it came: heard while the plugin gives none.
    dry: Box<[f32; BLOCK_SAMPLES]>,
    /// Whether the last block that came out was the plugin's.
    wet: bool,
    /// Blocks in a row that were sent and did not come back in time.
    missed: u32,
}

impl Insert {
    pub(crate) fn new(plugin: &Arc<Plugin>) -> Self {
        let (returns, returned) = mpsc::sync_channel(2 * QUEUE);
        let host = plugin.host();
        if let Some(host) = &host {
            *lock(&host.link.returned) = Some(returns);
        }
        Self {
            plugin: Arc::clone(plugin),
            host,
            returned,
            number: 0,
            sent: false,
            dry: Box::new([0.0; BLOCK_SAMPLES]),
            wet: false,
            missed: 0,
        }
    }

    /// Whether it is the insert of `plugin`.
    pub(crate) fn is_of(&self, plugin: &Arc<Plugin>) -> bool {
        Arc::ptr_eq(&self.plugin, plugin)
    }

    /// Takes the next block in and gives the one before it back: through the plugin, or as it
    /// came while the plugin loads, is late or is gone.
    pub(crate) fn process(&mut self, block: &mut [f32]) {
        let Ok(block) = <&mut [f32; BLOCK_SAMPLES]>::try_from(block) else {
            debug_assert!(false, "the mixer works in blocks of {BLOCK_FRAMES} frames");
            return;
        };
        let wet = self.sent.then(|| self.receive()).flatten();
        self.number += 1;
        self.sent = self.host.as_ref().is_some_and(|host| {
            let next = Block {
                number: self.number,
                samples: *block,
            };
            host.link.ready.load(Ordering::Acquire)
                && host.commands.try_send(ToHost::Block(next)).is_ok()
        });
        std::mem::swap(block, &mut self.dry);
        let Some(wet) = wet else {
            self.wet = false;
            return;
        };
        // Coming in, the plugin fades in over the sound without it instead of clicking.
        let fade = !std::mem::replace(&mut self.wet, true);
        for (index, (sample, wet)) in block.iter_mut().zip(wet.samples).enumerate() {
            // What a plugin gives is not trusted: a NaN would stay in the filters after it.
            let wet = if wet.is_finite() { wet } else { 0.0 };
            let share = if fade {
                (index / 2) as f32 / BLOCK_FRAMES as f32
            } else {
                1.0
            };
            *sample += (wet - *sample) * share;
        }
    }

    /// The plugin's answer to the block that went in last. One that is late is waited for once;
    /// after that only what is there already is taken, until it has caught up.
    fn receive(&mut self) -> Option<Block> {
        let patience = if self.missed == 0 {
            PATIENCE
        } else {
            Duration::ZERO
        };
        let deadline = Instant::now() + patience;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.returned.recv_timeout(left) {
                Ok(block) if block.number == self.number => {
                    self.missed = 0;
                    return Some(block);
                }
                // One that came too late.
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return None,
            }
        }
        self.missed += 1;
        if self.missed == HUNG_AFTER
            && let Some(host) = &self.host
        {
            host.link.fail(PluginFailure::NotResponding);
        }
        None
    }
}

// ---------------------------------------------------------------------------------------------
// Finding plugins
// ---------------------------------------------------------------------------------------------

/// How deep below a plugin folder plugins are looked for: vendors keep them in folders.
const DEPTH: usize = 4;

/// See [`crate::find_plugins`].
pub(crate) fn find(folders: &[PathBuf]) -> Vec<PluginFile> {
    fn visit(folder: &Path, depth: usize, found: &mut Vec<PluginFile>) {
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            let path = entry.path();
            if is_vst3(&path) {
                // A bundle is a folder; what is in it is its own.
                let name = path.file_stem().unwrap_or_default().to_string_lossy();
                found.push(PluginFile {
                    name: name.into_owned(),
                    path: path.clone(),
                });
            } else if depth > 0 && path.is_dir() {
                visit(&path, depth - 1, found);
            }
        }
    }
    let mut found = Vec::new();
    folders
        .iter()
        .for_each(|folder| visit(folder, DEPTH, &mut found));
    found.sort_by_cached_key(|plugin| (plugin.name.to_lowercase(), plugin.path.clone()));
    // A folder and one inside it both list what is in the inner one.
    found.dedup();
    found
}

/// See [`crate::inspect_plugin`].
pub(crate) fn inspect(path: &Path, folders: &[PathBuf]) -> Result<Vec<PluginClass>, PluginFailure> {
    if !allowed(path, folders) {
        return Err(PluginFailure::OutsideFolders);
    }
    if !path.exists() {
        return Err(PluginFailure::NotFound);
    }
    let failed = |error: io::Error| PluginFailure::Unusable(error.to_string());
    let (mut child, mut to, mut from) = spawn().map_err(failed)?;
    let (answers, answer) = mpsc::channel();
    let asked = ToHost::Inspect(path.to_owned()).write(&mut to);
    std::thread::spawn(move || {
        let _ = answers.send(FromHost::read(&mut from, &mut Vec::new()));
    });
    let answer = asked.map(|()| answer.recv_timeout(INSPECTION));
    let _ = child.kill();
    let _ = child.wait();
    match answer {
        Ok(Ok(Ok(FromHost::Classes(classes)))) => Ok(classes),
        Ok(Ok(Ok(FromHost::Failed(failure)))) => Err(failure),
        Ok(Err(_)) => Err(PluginFailure::NotResponding),
        _ => Err(PluginFailure::Crashed),
    }
}

#[cfg(test)]
mod tests;
