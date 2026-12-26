//! VST3 plugins in their host processes, through the engine's own operations: a plugin is found,
//! heard, edited, kept over a restart of its host, and one that crashes or hangs is bypassed while
//! the mixer goes on. The plugin is `examples/test_plugin.rs`, which has no window, and the sound
//! is the engine's synthetic one: nothing is opened and nobody has to be there.
//!
//! With `STREAMGG_TEST_PLUGIN=<a .vst3 file>` it runs that plugin instead, and shows its window for
//! a few seconds.
//!
//! This program is also the host: the engine starts the program it is in.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::TempDir;
use serde_json::json;
use streamgg_engine::{
    Engine, FilterId, FilterKind, MediaConfig, NewFilter, NewSource, PluginFailure, PluginStatus,
    SourceId, SourceKind,
};

/// Half decibels below full scale, as the meters count: the synthetic tone's peak is -6 dBFS, and
/// the plugin takes 6 dB (a gain of a half) or 12 (a quarter) from it.
const DRY: u8 = 12;
const HALF: u8 = 24;
const QUARTER: u8 = 36;

fn main() {
    streamgg_engine::run_plugin_host_if_asked();
    if !streamgg_engine::MEDIA_BACKEND_AVAILABLE {
        println!("native_plugin: this system has no native engine");
        return;
    }
    let folder = format!("streamgg-native-plugin-{}", std::process::id());
    let dir = TempDir(std::env::temp_dir().join(folder));
    if let Some(plugin) = std::env::var_os("STREAMGG_TEST_PLUGIN") {
        return real(Path::new(&plugin), &dir.0);
    }
    let plugins = dir.0.join("plugins");
    let plugin = install(&plugins.join("Vendor"));
    let elsewhere = install(&dir.0.join("downloads"));

    let folders = vec![plugins.clone(), plugins.join("Vendor")];
    let found = streamgg_engine::find_plugins(&folders);
    assert_eq!(found.len(), 1, "listed once: {found:?}");
    assert_eq!((&*found[0].name, &found[0].path), ("Test gain", &plugin));
    let started = Instant::now();
    let classes = streamgg_engine::inspect_plugin(&plugin, &folders).expect("it is looked into");
    println!("native_plugin: inspected in {:?}", started.elapsed());
    assert_eq!(classes.len(), 1, "the editor is no plugin: {classes:?}");
    let class = (&*classes[0].name, &*classes[0].vendor);
    assert_eq!(class, ("Test gain", "StreamGG"));
    let refused = streamgg_engine::inspect_plugin(&elsewhere, &folders);
    assert_eq!(refused, Err(PluginFailure::OutsideFolders));
    let way_out = plugins.join("../downloads/Test gain.vst3");
    let refused = streamgg_engine::inspect_plugin(&way_out, &folders);
    assert_eq!(refused, Err(PluginFailure::OutsideFolders));

    let Some(mut test) = Test::start(&dir.0, folders) else {
        return;
    };
    let mic = test.mic;
    test.level(DRY);

    let path = plugin.to_str().unwrap();
    let gain = test.add(json!({ "plugin_path": path, "class_id": classes[0].id }));
    test.level(HALF);
    assert_eq!(
        test.status(gain),
        Some(PluginStatus::Running { editor: true })
    );
    println!("native_plugin: a host uses {}", cost());

    // An edit is heard, and saved in the collection.
    test.engine.open_plugin_editor(mic, gain, false).unwrap();
    test.level(QUARTER);
    test.until("the state", |test| test.setting(gain, "state").is_some());
    assert_eq!(test.setting(gain, "state").as_deref(), Some("000000803e."));
    assert_eq!(
        test.status(gain),
        Some(PluginStatus::Running { editor: false })
    );

    // Off, there is no process. On again, a new one has what the plugin saved.
    test.engine.set_filter_enabled(mic, gain, false).unwrap();
    test.level(DRY);
    test.until("no status", |test| test.status(gain).is_none());
    test.no_hosts();
    test.engine.set_filter_enabled(mic, gain, true).unwrap();
    test.level(QUARTER);

    // One from somewhere else, as in a collection that somebody shared, is not loaded.
    let stranger = test.add(json!({ "plugin_path": elsewhere.to_str().unwrap() }));
    let outside = PluginStatus::Failed(PluginFailure::OutsideFolders);
    test.until("the refusal", |test| {
        test.status(stranger).as_ref() == Some(&outside)
    });
    test.level(QUARTER);
    test.engine.remove_filter(mic, stranger).unwrap();

    // One that crashes leaves the sound as it was, the other plugin's effect included.
    let crash = test.add(json!({ "plugin_path": path, "state": "010000003f." }));
    let crashed = PluginStatus::Failed(PluginFailure::Crashed);
    test.until("the crash", |test| {
        test.status(crash).as_ref() == Some(&crashed)
    });
    test.level(QUARTER);
    test.engine.restart_plugin(mic, crash).unwrap();
    test.until("the restart", |test| {
        test.status(crash).as_ref() != Some(&crashed)
    });
    test.until("the crash again", |test| {
        test.status(crash).as_ref() == Some(&crashed)
    });
    test.engine.remove_filter(mic, crash).unwrap();

    // One that hangs does too, and is ended after a while.
    let hang = test.add(json!({ "plugin_path": path, "state": "020000003f." }));
    let running = PluginStatus::Running { editor: true };
    test.until("the start", |test| {
        test.status(hang).as_ref() == Some(&running)
    });
    test.level(QUARTER);
    let hung = PluginStatus::Failed(PluginFailure::NotResponding);
    test.until("the hang", |test| test.status(hang).as_ref() == Some(&hung));
    test.level(QUARTER);

    // Nothing listens: nothing runs.
    test.engine.stop_meters();
    test.no_hosts();
    test.engine.stop_media();
    println!("native_plugin: ok");
}

/// A plugin from the disk: what is in it, whether it runs, what it costs and its window.
fn real(plugin: &Path, dir: &Path) {
    let folders = vec![plugin.parent().expect("it is in a folder").to_owned()];
    let started = Instant::now();
    let classes = streamgg_engine::inspect_plugin(plugin, &folders).expect("it is looked into");
    println!("native_plugin: {classes:?} in {:?}", started.elapsed());
    let Some(mut test) = Test::start(dir, folders) else {
        return;
    };
    let path = plugin.to_str().unwrap();
    let id = test.add(json!({ "plugin_path": path, "class_id": classes[0].id }));
    let runs = |test: &Test| matches!(test.status(id), Some(PluginStatus::Running { .. }));
    test.until("the plugin", runs);
    test.engine.open_plugin_editor(test.mic, id, false).unwrap();
    let shown = Instant::now();
    for second in 1..=8 {
        test.until("the end", |_| shown.elapsed() > Duration::from_secs(second));
        let level = f32::from(test.engine.meter_frame().unwrap()[2 + 8 + 4]) / 2.0;
        println!("native_plugin: after {second} s the peak is -{level} dB");
    }
    let state = test.setting(id, "state").map(|state| state.len() / 2);
    println!(
        "native_plugin: a state of {state:?} bytes, a host uses {}",
        cost()
    );
    assert!(runs(&test));
    test.engine.stop_meters();
    test.engine.stop_media();
    test.no_hosts();
}

struct Test {
    engine: Engine,
    mic: SourceId,
}

impl Test {
    /// The engine with a microphone that hears a tone; `None` when it does not start here.
    fn start(dir: &Path, folders: Vec<PathBuf>) -> Option<Self> {
        let mut engine = Engine::open(dir.join("collections"), |_| {}).expect("the engine opens");
        let config = MediaConfig {
            fps: 30,
            recording_dir: dir.join("recordings"),
            browser_data_dir: dir.join("browser"),
            channels: Default::default(),
        };
        if let Err(error) = engine.start_media(config) {
            println!("native_plugin: skipped, the native engine did not start: {error}");
            return None;
        }
        engine.use_synthetic_audio().unwrap();
        engine.set_plugin_folders(folders);
        let source = NewSource {
            kind: SourceKind::AudioInput,
            name: "Mic".into(),
            settings: Default::default(),
            tipgg_widget: None,
        };
        let mic = engine.create_source(None, source).unwrap();
        Some(Self { engine, mic })
    }

    fn add(&mut self, settings: serde_json::Value) -> FilterId {
        let count = self
            .engine
            .sources()
            .iter()
            .map(|s| s.filters.len())
            .sum::<usize>();
        let filter = NewFilter {
            kind: FilterKind::Vst3,
            name: format!("Plugin {count}"),
            settings: settings.as_object().cloned().unwrap(),
        };
        self.engine.add_filter(self.mic, filter).unwrap()
    }

    fn filter(&self, id: FilterId) -> streamgg_engine::Filter {
        let sources = self.engine.sources();
        let mut filters = sources.iter().flat_map(|source| &source.filters);
        filters.find(|filter| filter.id == id).cloned().unwrap()
    }

    fn status(&self, id: FilterId) -> Option<PluginStatus> {
        self.filter(id).plugin
    }

    fn setting(&self, id: FilterId, key: &str) -> Option<String> {
        self.filter(id)
            .settings
            .get(key)?
            .as_str()
            .map(str::to_owned)
    }

    /// Waits, with the meters read, until `done`.
    fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done(self) {
            assert!(Instant::now() < deadline, "{what} never came");
            self.engine.pump_media();
            self.engine.meter_frame();
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    /// Waits until the microphone's peak is `wanted` and stays there for half a second.
    fn level(&mut self, wanted: u8) {
        let deadline = Instant::now() + Duration::from_secs(20);
        let (mut steady, mut last) = (0, 0);
        while steady < 15 {
            assert!(
                Instant::now() < deadline,
                "the level is {last}, not {wanted}"
            );
            self.engine.pump_media();
            let frame = self.engine.meter_frame().unwrap();
            // Version, count, then for the mix and each channel its id and four levels.
            last = frame[2 + 8 + 4];
            steady = if last == wanted { steady + 1 } else { 0 };
            std::thread::sleep(Duration::from_millis(33));
        }
    }

    /// Waits until this process has no host left.
    fn no_hosts(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !hosts().is_empty() {
            assert!(Instant::now() < deadline, "a host stayed: {:?}", hosts());
            self.engine.pump_media();
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// The process ids of the hosts this process started.
fn hosts() -> Vec<String> {
    let me = std::process::id();
    let listed = if cfg!(windows) {
        let query = format!(
            "(Get-CimInstance Win32_Process -Filter 'ParentProcessId={me}' | \
             Where-Object {{ $_.Name -ne 'powershell.exe' -and \
             $_.CommandLine -like '*--plugin-host*' }}).ProcessId"
        );
        Command::new("powershell")
            .args(["-NoProfile", "-Command", &query])
            .output()
    } else {
        Command::new("pgrep")
            .args(["-P", &me.to_string(), "-f", "plugin-host"])
            .output()
    };
    let listed = String::from_utf8(listed.expect("the processes are listed").stdout).unwrap();
    listed.split_whitespace().map(str::to_owned).collect()
}

/// The memory (KB) and processor time of the hosts that run.
fn cost() -> String {
    if cfg!(windows) {
        return "(not measured here)".into();
    }
    let hosts = hosts().join(",");
    let ps = Command::new("ps")
        .args(["-o", "rss=,cputime=", "-p", &hosts])
        .output();
    String::from_utf8_lossy(&ps.unwrap().stdout)
        .trim()
        .to_owned()
}

/// Puts the test plugin into `folder` as a user has it: a bundle on macOS, a DLL on Windows.
fn install(folder: &Path) -> PathBuf {
    let plugin = folder.join("Test gain.vst3");
    let installed = if cfg!(windows) {
        plugin.clone()
    } else {
        let contents = plugin.join("Contents");
        std::fs::create_dir_all(contents.join("MacOS")).unwrap();
        let list = "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict>\
                    <key>CFBundleExecutable</key><string>Test gain</string>\
                    <key>CFBundleIdentifier</key><string>co.streamgg.test-gain</string>\
                    <key>CFBundlePackageType</key><string>BNDL</string></dict></plist>";
        std::fs::write(contents.join("Info.plist"), list).unwrap();
        contents.join("MacOS/Test gain")
    };
    std::fs::create_dir_all(folder).unwrap();
    std::fs::copy(built(), installed).unwrap();
    plugin
}

/// The test plugin's library, as cargo built it: where that is depends on cargo's version.
fn built() -> PathBuf {
    let mut cargo = Command::new(env!("CARGO"));
    cargo.args(["build", "-p", "streamgg-engine", "--example", "test_plugin"]);
    cargo.arg("--message-format=json");
    if !cfg!(debug_assertions) {
        cargo.arg("--release");
    }
    let output = cargo.stderr(Stdio::inherit()).output().expect("cargo runs");
    assert!(output.status.success(), "the test plugin does not build");
    let messages = String::from_utf8(output.stdout).unwrap();
    let files = messages.lines().filter_map(|line| {
        let message: serde_json::Value = serde_json::from_str(line).ok()?;
        let ours = message["target"]["name"] == "test_plugin";
        ours.then(|| message["filenames"].as_array().cloned())?
    });
    let mut files = files
        .flatten()
        .filter_map(|file| Some(PathBuf::from(file.as_str()?)));
    let library = |file: &PathBuf| {
        let extension = file.extension().and_then(|extension| extension.to_str());
        matches!(extension, Some("dll" | "dylib"))
    };
    files.find(library).expect("cargo names the library")
}
