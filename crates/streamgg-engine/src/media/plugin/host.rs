//! The host process: this program, started with [`super::HOST_ARGUMENT`]. It loads one plugin, runs
//! the blocks that come in through it, shows its window and says when its settings change.
//!
//! - The **main thread** has the system's event loop (`os`), which a plugin's window needs. Every
//!   call to the plugin but `process` is made there. Other threads hand it work with [`os::post`].
//! - The **reader** takes what the engine says. When the engine's end of the pipe closes, because
//!   the plugin is no longer needed or StreamGG is gone in whatever way, the process ends, also
//!   when the plugin hangs.
//! - The **audio thread** runs `process`.

// The constants of the VST3 headers are signed on Windows and unsigned elsewhere.
#![allow(clippy::unnecessary_cast)]

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::fs::File;
use std::io::{BufReader, BufWriter};
use std::path::Path;
use std::ptr::null_mut;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use vst3::Steinberg::Vst::*;
use vst3::Steinberg::*;
use vst3::{ComPtr, ComWrapper, Interface};

use super::super::audio::{BLOCK_FRAMES, BLOCK_SAMPLES, RATE};
use super::super::platform;
use super::vst::{Application, Changes, Edits, Frame, Handler, Said, Stream, bytes_of, text};
use super::{Block, Editor, FromHost, Load, State, ToHost, hex, lock, os};
use crate::{PluginClass, PluginFailure};

/// The class category of what processes sound; a file also lists its editors.
const PROCESSOR: &str = "Audio Module Class";

/// How long the settings have to stay the same before they are saved.
const SETTLED: Duration = Duration::from_millis(500);

/// How long the main thread may take to let the plugin go before the process ends without it.
const LAST_WORDS: Duration = Duration::from_secs(2);

/// Where the engine is told things. A file of its own: see `os::keep_stdout`.
static ENGINE: OnceLock<Mutex<BufWriter<File>>> = OnceLock::new();

fn tell(what: &FromHost) {
    let said = ENGINE.get().map(|engine| what.write(&mut *lock(engine)));
    if !matches!(said, Some(Ok(()))) {
        // Nobody listens any more.
        std::process::exit(0);
    }
}

fn give_up(failure: PluginFailure) -> ! {
    tell(&FromHost::Failed(failure));
    std::process::exit(1)
}

/// The host's `main`. Never returns.
pub(crate) fn run() -> ! {
    // Before any plugin's code runs: what it prints must not end up between the frames.
    let engine = os::keep_stdout();
    let _ = ENGINE.set(Mutex::new(BufWriter::new(engine)));
    os::run(|| {
        let reader = std::thread::Builder::new().name("engine".into());
        if let Err(error) = reader.spawn(listen) {
            give_up(PluginFailure::Unusable(error.to_string()));
        }
    })
}

/// The reader's thread.
fn listen() {
    let (blocks, inbox) = mpsc::channel();
    let mut inbox = Some(inbox);
    let mut from = BufReader::with_capacity(2 * super::BLOCK_BYTES, std::io::stdin());
    let mut body = Vec::new();
    while let Ok(said) = ToHost::read(&mut from, &mut body) {
        match said {
            ToHost::Block(block) => {
                let _ = blocks.send(block);
            }
            ToHost::Load(load) => {
                if let Some(inbox) = inbox.take() {
                    os::post(move || start(&load, inbox));
                }
            }
            ToHost::ShowEditor(editor) => os::post(move || {
                if let Some(session) = session() {
                    session.show_editor(&editor);
                }
            }),
            ToHost::Inspect(path) => os::post(move || match Module::open(&path) {
                Ok(file) => {
                    let classes = file.classes().into_iter().map(|(_, class)| class);
                    let classes: Vec<_> = classes.collect();
                    if classes.is_empty() {
                        give_up(PluginFailure::Unusable("no audio effect is in it".into()));
                    }
                    tell(&FromHost::Classes(classes));
                }
                Err(why) => give_up(PluginFailure::Unusable(why)),
            }),
        }
    }
    os::post(|| {
        if let Some(session) = SESSION.take() {
            session.end();
        }
        std::process::exit(0);
    });
    std::thread::sleep(LAST_WORDS);
    std::process::exit(0);
}

thread_local! {
    /// The plugin that runs. The main thread's. Taken out before the plugin is called, which may
    /// call back.
    static SESSION: RefCell<Option<Rc<Session>>> = const { RefCell::new(None) };
}

fn session() -> Option<Rc<Session>> {
    SESSION.with_borrow(Clone::clone)
}

fn start(load: &Load, inbox: Receiver<Block>) {
    let session = match Session::new(load) {
        Ok(session) => Rc::new(session),
        Err(why) => give_up(PluginFailure::Unusable(why)),
    };
    let (processor, edits) = (Arc::clone(&session.processor), Arc::clone(&session.edits));
    let audio = std::thread::Builder::new().name("audio".into());
    if let Err(error) = audio.spawn(move || process(&inbox, &processor, &edits)) {
        give_up(PluginFailure::Unusable(error.to_string()));
    }
    SESSION.set(Some(session));
    tell(&FromHost::Ready);
}

/// The audio thread.
fn process(inbox: &Receiver<Block>, processor: &Mutex<Processor>, edits: &Edits) {
    platform::render_thread_started();
    // A process without a window is one the system slows down; this one is being heard.
    platform::render_thread_active(true);
    for mut block in inbox {
        let edited = std::mem::take(&mut *lock(edits));
        let moved = lock(processor).process(&mut block.samples, &edited);
        tell(&FromHost::Block(block));
        if !moved.is_empty() {
            os::post(move || {
                if let Some(session) = session() {
                    session.show_values(&moved);
                }
            });
        }
    }
}

fn check(result: tresult, what: &str) -> Result<(), String> {
    // `kResultFalse` is a plugin that has nothing to do there.
    if result == kResultOk || result == kResultFalse || result == kNotImplemented {
        Ok(())
    } else {
        Err(format!("{what} failed ({result:#x})"))
    }
}

// ---------------------------------------------------------------------------------------------
// The plugin's file
// ---------------------------------------------------------------------------------------------

/// A plugin's library, loaded for as long as the process lives: plugins leave threads and timers
/// behind that unloading would pull the code from under.
struct Module {
    factory: ComPtr<IPluginFactory>,
}

impl Module {
    fn open(path: &Path) -> Result<Self, String> {
        let get_factory = os::load(path)?;
        // SAFETY: the entry point every VST3 module exports, called after the module's own
        // initialisation; it hands over a reference.
        let factory = unsafe { ComPtr::from_raw(get_factory()) };
        let factory = factory.ok_or("the file has no plugin factory")?;
        if let Some(factory) = factory.cast::<IPluginFactory3>() {
            let application = ComWrapper::new(Application).to_com_ptr::<FUnknown>();
            let context = application.map_or(null_mut(), ComPtr::into_raw);
            // SAFETY: the host's object, whose reference is kept for as long as the process lives.
            unsafe { factory.setHostContext(context) };
        }
        Ok(Self { factory })
    }

    /// The effects in the file, or whatever processes sound when it does not say what is one.
    fn classes(&self) -> Vec<(TUID, PluginClass)> {
        let detailed = self.factory.cast::<IPluginFactory2>();
        let mut found = Vec::new();
        // SAFETY: the structs are plain data, for which zeros are valid, and the factory fills
        // them in.
        unsafe {
            for index in 0..self.factory.countClasses() {
                let mut info: PClassInfo = std::mem::zeroed();
                if self.factory.getClassInfo(index, &mut info) != kResultOk
                    || text(&info.category) != PROCESSOR
                {
                    continue;
                }
                let mut more: PClassInfo2 = std::mem::zeroed();
                let known = detailed
                    .as_ref()
                    .is_some_and(|f| f.getClassInfo2(index, &mut more) == kResultOk);
                let kinds = text(&more.subCategories);
                let effect = !known || kinds.is_empty() || kinds.split('|').any(|k| k == "Fx");
                let class = PluginClass {
                    id: hex(&bytes_of(&info.cid)),
                    name: text(&info.name),
                    vendor: text(&more.vendor),
                };
                found.push((effect, (info.cid, class)));
            }
        }
        let effects = found.iter().any(|(effect, _)| *effect);
        let wanted = found.into_iter().filter(|(effect, _)| *effect || !effects);
        wanted.map(|(_, class)| class).collect()
    }

    fn make<I: Interface>(&self, class: &TUID) -> Option<ComPtr<I>> {
        let mut object = null_mut();
        // SAFETY: both ids are 16 bytes, and what the factory writes is an `I` it hands over.
        unsafe {
            let made =
                self.factory
                    .createInstance(class.as_ptr(), I::IID.as_ptr().cast(), &mut object);
            (made == kResultOk).then(|| ComPtr::from_raw(object.cast()))?
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The sound
// ---------------------------------------------------------------------------------------------

/// The buffers of one bus: a plugin gets one for every channel of every bus it has, also of those
/// that are not used.
struct Bus {
    channels: Vec<Box<[f32; BLOCK_FRAMES]>>,
    pointers: Vec<*mut f32>,
}

impl Bus {
    fn new(channels: usize) -> Self {
        let mut channels: Vec<_> = (0..channels)
            .map(|_| Box::new([0.0; BLOCK_FRAMES]))
            .collect();
        let pointers = channels.iter_mut().map(|channel| channel.as_mut_ptr());
        let pointers = pointers.collect();
        Self { channels, pointers }
    }

    fn buffers(&mut self, silent: bool) -> AudioBusBuffers {
        let count = self.channels.len();
        AudioBusBuffers {
            numChannels: count as i32,
            silenceFlags: if silent {
                (1u64 << count.min(63)) - 1
            } else {
                0
            },
            __field0: AudioBusBuffers__type0 {
                channelBuffers32: self.pointers.as_mut_ptr(),
            },
        }
    }
}

struct Processor {
    component: ComPtr<IComponent>,
    processor: ComPtr<IAudioProcessor>,
    inputs: Vec<Bus>,
    outputs: Vec<Bus>,
    active: bool,
    /// Frames processed so far: the project's time.
    time: i64,
}

// SAFETY: `process` is meant for a thread of its own; the `Mutex` around this keeps every other
// call that may not run beside it apart. The buffers' pointers are to what this owns.
unsafe impl Send for Processor {}

const AUDIO: MediaType = MediaTypes_::kAudio as MediaType;
const INPUT: BusDirection = BusDirections_::kInput as BusDirection;
const OUTPUT: BusDirection = BusDirections_::kOutput as BusDirection;

impl Processor {
    /// Sets the plugin up for the mixer's blocks: 48 kHz, 1024 frames, stereo in the main buses
    /// when it takes that and what it has otherwise. Called again when its buses changed.
    fn activate(&mut self) -> Result<(), String> {
        self.deactivate();
        let (component, processor) = (&self.component, &self.processor);
        // SAFETY: the order of calls VST3 asks for, with structs and lists that outlive each call.
        unsafe {
            let buses = |direction| component.getBusCount(AUDIO, direction).max(0);
            let (inputs, outputs) = (buses(INPUT), buses(OUTPUT));
            if inputs == 0 || outputs == 0 {
                return Err("it is not an effect: it takes or gives no sound".into());
            }
            if processor.canProcessSampleSize(SymbolicSampleSizes_::kSample32 as i32) != kResultOk {
                return Err("it does not process 32-bit samples".into());
            }
            let arrangements = |direction, count| -> Vec<SpeakerArrangement> {
                let now = (0..count).map(|index| {
                    let mut arrangement = SpeakerArr::kEmpty;
                    processor.getBusArrangement(direction, index, &mut arrangement);
                    arrangement
                });
                now.collect()
            };
            let mut wanted = [arrangements(INPUT, inputs), arrangements(OUTPUT, outputs)];
            wanted[0][0] = SpeakerArr::kStereo;
            wanted[1][0] = SpeakerArr::kStereo;
            let [ins, outs] = &mut wanted;
            // One that refuses keeps what it had, which is asked for below.
            processor.setBusArrangements(ins.as_mut_ptr(), inputs, outs.as_mut_ptr(), outputs);

            let mut setup = ProcessSetup {
                processMode: ProcessModes_::kRealtime as i32,
                symbolicSampleSize: SymbolicSampleSizes_::kSample32 as i32,
                maxSamplesPerBlock: BLOCK_FRAMES as i32,
                sampleRate: f64::from(RATE),
            };
            check(processor.setupProcessing(&mut setup), "setupProcessing")?;
            let made = |direction, count| -> Vec<Bus> {
                let made = (0..count).map(|index| {
                    let mut info: BusInfo = std::mem::zeroed();
                    component.getBusInfo(AUDIO, direction, index, &mut info);
                    component.activateBus(AUDIO, direction, index, TBool::from(index == 0));
                    Bus::new(info.channelCount.clamp(0, 64) as usize)
                });
                made.collect()
            };
            self.inputs = made(INPUT, inputs);
            self.outputs = made(OUTPUT, outputs);
            check(component.setActive(1), "setActive")?;
            check(processor.setProcessing(1), "setProcessing")?;
        }
        self.active = true;
        Ok(())
    }

    fn deactivate(&mut self) {
        if std::mem::take(&mut self.active) {
            // SAFETY: the reverse of `activate`.
            unsafe {
                self.processor.setProcessing(0);
                self.component.setActive(0);
            }
        }
    }

    /// Runs one interleaved stereo block through the plugin, in place, after the parameters that
    /// were `edited`. Returns the parameters the plugin itself moved: its meters. A plugin that is
    /// not active or fails leaves the block as it is.
    fn process(
        &mut self,
        samples: &mut [f32; BLOCK_SAMPLES],
        edited: &[(ParamID, ParamValue)],
    ) -> Vec<(ParamID, ParamValue)> {
        if !self.active {
            return Vec::new();
        }
        let frames = samples.as_chunks_mut::<2>().0;
        let silent = frames.as_flattened().iter().all(|sample| *sample == 0.0);
        match &mut self.inputs[0].channels[..] {
            [] => {}
            [mono] => (mono.iter_mut().zip(&*frames)).for_each(|(to, [l, r])| *to = (l + r) * 0.5),
            [left, right, ..] => {
                for (index, frame) in frames.iter().enumerate() {
                    (left[index], right[index]) = (frame[0], frame[1]);
                }
            }
        }
        let main = |index: usize| index == 0 && !silent;
        let inputs = self.inputs.iter_mut().enumerate();
        let mut inputs: Vec<_> = inputs.map(|(i, bus)| bus.buffers(!main(i))).collect();
        let mut outputs: Vec<_> = self
            .outputs
            .iter_mut()
            .map(|bus| bus.buffers(false))
            .collect();
        let (asked, answered) = (Changes::new(edited), Changes::new(&[]));
        let raw = |changes: &ComWrapper<Changes>| {
            let changes = changes.as_com_ref::<IParameterChanges>();
            changes.map_or(null_mut(), |changes| changes.as_ptr())
        };
        let flags = ProcessContext_::StatesAndFlags_::kPlaying
            | ProcessContext_::StatesAndFlags_::kContTimeValid
            | ProcessContext_::StatesAndFlags_::kTempoValid
            | ProcessContext_::StatesAndFlags_::kTimeSigValid;
        // SAFETY: plain data, for which zeros are valid.
        let mut context: ProcessContext = unsafe { std::mem::zeroed() };
        context.state = flags as u32;
        context.sampleRate = f64::from(RATE);
        context.projectTimeSamples = self.time;
        context.continousTimeSamples = self.time;
        context.tempo = 120.0;
        context.timeSigNumerator = 4;
        context.timeSigDenominator = 4;
        self.time += BLOCK_FRAMES as i64;
        let mut data = ProcessData {
            processMode: ProcessModes_::kRealtime as i32,
            symbolicSampleSize: SymbolicSampleSizes_::kSample32 as i32,
            numSamples: BLOCK_FRAMES as i32,
            numInputs: inputs.len() as i32,
            numOutputs: outputs.len() as i32,
            inputs: inputs.as_mut_ptr(),
            outputs: outputs.as_mut_ptr(),
            inputParameterChanges: raw(&asked),
            outputParameterChanges: raw(&answered),
            inputEvents: null_mut(),
            outputEvents: null_mut(),
            processContext: &mut context,
        };
        // SAFETY: every pointer is to something that outlives the call, with the sizes it says.
        if unsafe { self.processor.process(&mut data) } != kResultOk {
            return Vec::new();
        }
        match &self.outputs[0].channels[..] {
            [] => {}
            [mono] => (frames.iter_mut().zip(mono.iter())).for_each(|(to, from)| *to = [*from; 2]),
            [left, right, ..] => {
                for (index, frame) in frames.iter_mut().enumerate() {
                    *frame = [left[index], right[index]];
                }
            }
        }
        answered.last()
    }
}

// ---------------------------------------------------------------------------------------------
// The plugin on the main thread
// ---------------------------------------------------------------------------------------------

struct Session {
    component: ComPtr<IComponent>,
    /// The half that has the parameters and the window. A plugin may have none.
    controller: Option<ComPtr<IEditController>>,
    /// Whether that is the same object as `component`.
    single: bool,
    processor: Arc<Mutex<Processor>>,
    edits: Edits,
    /// What was saved last.
    saved: RefCell<State>,
    /// When a setting changed last, while a save is due.
    edited: Cell<Option<Instant>>,
    view: RefCell<Option<(ComPtr<IPlugView>, Rc<os::Window>)>>,
}

impl Session {
    fn new(load: &Load) -> Result<Self, String> {
        let file = Module::open(&load.path)?;
        let mut classes = file.classes().into_iter();
        let class = match &load.class {
            Some(wanted) => classes.find(|(_, class)| class.id == *wanted),
            None => classes.next(),
        };
        let (id, _) = class.ok_or("the file does not have this plugin")?;
        let component = file.make::<IComponent>(&id);
        let component = component.ok_or("the plugin could not be made")?;
        let application = ComWrapper::new(Application).to_com_ptr::<FUnknown>();
        let context = application.map_or(null_mut(), ComPtr::into_raw);
        // SAFETY: the host's object, whose reference is kept for as long as the process lives.
        check(unsafe { component.initialize(context) }, "initialize")?;

        let own = component.cast::<IEditController>();
        let single = own.is_some();
        let controller = own.or_else(|| {
            let mut id: TUID = [0; 16];
            // SAFETY: room for the id the component writes; the controller is initialised before
            // anything else is asked of it.
            unsafe {
                (component.getControllerClassId(&mut id) == kResultOk).then_some(())?;
                let controller = file.make::<IEditController>(&id)?;
                (controller.initialize(context) == kResultOk).then_some(controller)
            }
        });
        let edits = Edits::default();
        if let Some(controller) = &controller {
            let handler = ComWrapper::new(Handler {
                edits: Arc::clone(&edits),
                say: hear,
            });
            let handler = handler.to_com_ptr::<IComponentHandler>();
            let points = component
                .cast::<IConnectionPoint>()
                .zip(controller.cast::<IConnectionPoint>());
            // SAFETY: each keeps its own reference; ours is kept for the process' life for those
            // that do not.
            unsafe {
                controller.setComponentHandler(handler.map_or(null_mut(), ComPtr::into_raw));
                if let Some((component, controller)) = points.filter(|_| !single) {
                    component.connect(controller.as_ptr());
                    controller.connect(component.as_ptr());
                }
            }
        }

        let processor = component.cast::<IAudioProcessor>();
        let processor = Processor {
            component: component.clone(),
            processor: processor.ok_or("the plugin does not process sound")?,
            inputs: Vec::new(),
            outputs: Vec::new(),
            active: false,
            time: 0,
        };
        let session = Self {
            component,
            controller,
            single,
            processor: Arc::new(Mutex::new(processor)),
            edits,
            saved: RefCell::default(),
            edited: Cell::new(None),
            view: RefCell::new(None),
        };
        session.restore(&load.state);
        lock(&session.processor).activate()?;
        *session.saved.borrow_mut() = session.state();
        Ok(session)
    }

    /// Gives both halves what they saved, and the editor's half what the processor is set to.
    fn restore(&self, state: &State) {
        let stream = |bytes: &[u8]| Stream::new(bytes).to_com_ptr::<IBStream>();
        // SAFETY: the streams outlive the calls.
        unsafe {
            if !state.component.is_empty()
                && let Some(stream) = stream(&state.component)
            {
                self.component.setState(stream.as_ptr());
            }
            let Some(controller) = self.controller.as_ref().filter(|_| !self.single) else {
                return;
            };
            if let Some(stream) = stream(&self.state().component) {
                controller.setComponentState(stream.as_ptr());
            }
            if !state.controller.is_empty()
                && let Some(stream) = stream(&state.controller)
            {
                controller.setState(stream.as_ptr());
            }
        }
    }

    fn state(&self) -> State {
        let written = |write: &dyn Fn(*mut IBStream) -> tresult| {
            let stream = Stream::new(&[]);
            let into = stream.as_com_ref::<IBStream>();
            let done = into.is_some_and(|into| write(into.as_ptr()) == kResultOk);
            if done {
                stream.bytes.take()
            } else {
                Vec::new()
            }
        };
        // SAFETY: the stream outlives the call.
        let component = written(&|stream| unsafe { self.component.getState(stream) });
        let controller = self.controller.as_ref().filter(|_| !self.single);
        let controller = controller.map(|controller| {
            // SAFETY: as above.
            written(&|stream| unsafe { controller.getState(stream) })
        });
        State {
            component,
            controller: controller.unwrap_or_default(),
        }
    }

    /// Tells the engine the plugin's settings, if they are others than it knows.
    fn save(&self) {
        self.edited.set(None);
        let state = self.state();
        if *self.saved.borrow() != state {
            self.saved.replace(state.clone());
            tell(&FromHost::State(state));
        }
    }

    /// A setting changed: saves once nothing did for a while.
    fn edited(&self) {
        if self.edited.replace(Some(Instant::now())).is_none() {
            save_in(SETTLED);
        }
    }

    fn restart(&self, flags: i32) {
        const AGAIN: i32 = RestartFlags_::kReloadComponent
            | RestartFlags_::kIoChanged
            | RestartFlags_::kLatencyChanged;
        if flags & AGAIN != 0
            && let Err(why) = lock(&self.processor).activate()
        {
            give_up(PluginFailure::Unusable(why));
        }
        self.edited();
    }

    /// Shows what the processor moved in the window: a gain reduction meter, say.
    fn show_values(&self, values: &[(ParamID, ParamValue)]) {
        if self.view.borrow().is_none() {
            return;
        }
        if let Some(controller) = &self.controller {
            for (id, value) in values {
                // SAFETY: two numbers.
                unsafe { controller.setParamNormalized(*id, *value) };
            }
        }
    }

    fn show_editor(&self, editor: &Editor) {
        if let Some((_, window)) = &*self.view.borrow() {
            window.focus();
            return;
        }
        if self.open_editor(editor).is_none() {
            tell(&FromHost::NoEditor);
        }
    }

    fn open_editor(&self, editor: &Editor) -> Option<()> {
        let controller = self.controller.as_ref()?;
        // SAFETY: the calls VST3 asks for, in their order: the view is asked for its size, gets
        // its frame and is put into a window that is there until `close_editor` removed it.
        unsafe {
            let view = ComPtr::from_raw(controller.createView(ViewType::kEditor))?;
            if view.isPlatformTypeSupported(os::VIEW_TYPE) != kResultOk {
                return None;
            }
            let mut size = ViewRect {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            let resizable = view.canResize() == kResultOk;
            let window = os::Window::new(&editor.title, resizable, editor.hidden_from_capture)?;
            let window = Rc::new(window);
            if let Some(scaled) = view.cast::<IPlugViewContentScaleSupport>() {
                scaled.setContentScaleFactor(window.scale());
            }
            view.getSize(&mut size);
            window.resize(size.right - size.left, size.bottom - size.top);
            let frame = ComWrapper::new(Frame { resize }).to_com_ptr::<IPlugFrame>();
            view.setFrame(frame.map_or(null_mut(), ComPtr::into_raw));
            // Before it is attached: a plugin asks for its size while it is.
            *self.view.borrow_mut() = Some((view.clone(), Rc::clone(&window)));
            if view.attached(window.parent(), os::VIEW_TYPE) != kResultOk {
                self.view.take();
                view.setFrame(null_mut());
                return None;
            }
            window.show();
        }
        Some(())
    }

    /// The user gave the window another size: `width` and `height` of what is inside it.
    fn resized(&self, width: i32, height: i32) {
        let view = self.view.borrow().clone();
        if let Some((view, _)) = view {
            let mut size = ViewRect {
                left: 0,
                top: 0,
                right: width,
                bottom: height,
            };
            // SAFETY: the size outlives the calls.
            unsafe {
                view.checkSizeConstraint(&mut size);
                view.onSize(&mut size);
            }
        }
    }

    fn close_editor(&self) {
        // Out of the cell first: the plugin may call back.
        let view = self.view.take();
        if let Some((view, window)) = view {
            // SAFETY: the reverse of `open_editor`, before the window goes.
            unsafe {
                view.removed();
                view.setFrame(null_mut());
            }
            drop(view);
            drop(window);
            self.save();
            tell(&FromHost::EditorClosed);
        }
    }

    /// Lets the plugin go: the process ends after this.
    fn end(&self) {
        self.close_editor();
        self.save();
        lock(&self.processor).deactivate();
        // SAFETY: nothing is asked of either half after this.
        unsafe {
            if let Some(controller) = self.controller.as_ref().filter(|_| !self.single) {
                controller.terminate();
            }
            self.component.terminate();
        }
    }
}

/// Saves on the main thread when no setting changed for [`SETTLED`]; looks again otherwise.
fn save_in(wait: Duration) {
    std::thread::spawn(move || {
        std::thread::sleep(wait);
        os::post(|| {
            let Some(session) = session() else { return };
            let since = session.edited.get().map(|edited| edited.elapsed());
            match since.map(|since| SETTLED.saturating_sub(since)) {
                Some(left) if !left.is_zero() => save_in(left),
                Some(_) => session.save(),
                None => {}
            }
        });
    });
}

/// What the plugin's editor said, from whatever thread.
fn hear(said: Said) {
    os::post(move || {
        if let Some(session) = session() {
            match said {
                Said::Edited => session.edited(),
                Said::Restart(flags) => session.restart(flags),
            }
        }
    });
}

/// The plugin asks for a window of another size.
fn resize(view: *mut IPlugView, mut size: ViewRect) -> tresult {
    let shown = session().and_then(|session| session.view.borrow().clone());
    let Some((ours, window)) = shown.filter(|(ours, _)| ours.as_ptr() == view) else {
        return kResultFalse;
    };
    window.resize(size.right - size.left, size.bottom - size.top);
    // SAFETY: the size outlives the call.
    unsafe { ours.onSize(&mut size) };
    kResultOk
}

/// For `os`: the user closed the window.
pub(super) fn window_closed() {
    if let Some(session) = session() {
        session.close_editor();
    }
}

/// For `os`: the user gave the window another size.
pub(super) fn window_resized(width: i32, height: i32) {
    if let Some(session) = session() {
        session.resized(width, height);
    }
}

/// The entry point of a VST3 module.
pub(super) type GetFactory = unsafe extern "system" fn() -> *mut IPluginFactory;

/// A symbol of a loaded module as that entry point.
///
/// # Safety
/// `symbol` is `GetPluginFactory` of a VST3 module.
pub(super) unsafe fn factory(symbol: *mut c_void) -> Option<GetFactory> {
    // SAFETY: as the caller says; a null pointer is `None`.
    unsafe { std::mem::transmute(symbol) }
}
