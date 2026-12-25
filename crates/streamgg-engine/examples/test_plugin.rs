//! The VST3 plugin of `tests/native_plugin.rs`: a gain that keeps its value, and that crashes or
//! hangs when the state it is given says so. After the `gain` example of the `vst3` crate.
#![allow(non_snake_case)]

use std::cell::Cell;
use std::ffi::{c_char, c_void};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};

use vst3::Steinberg::Vst::*;
use vst3::Steinberg::*;
use vst3::{Class, ComPtr, ComRef, ComWrapper, uid};

/// The state is a mode and the gain's four bytes.
const CRASHES: u8 = 1;
const HANGS: u8 = 2;

fn name(text: &str, field: &mut [c_char]) {
    for (to, from) in field.iter_mut().zip(text.bytes()) {
        *to = from as c_char;
    }
}

struct Processor {
    mode: AtomicU8,
    /// The bits of an `f32`.
    gain: AtomicU32,
}

impl Processor {
    const CID: TUID = uid(0x51A2_7C10, 0x11B5_4C0E, 0x9F0D_6E1C, 0x4A6B_0001);
}

impl Class for Processor {
    type Interfaces = (IComponent, IAudioProcessor);
}

impl IPluginBaseTrait for Processor {
    unsafe fn initialize(&self, _: *mut FUnknown) -> tresult {
        kResultOk
    }
    unsafe fn terminate(&self) -> tresult {
        kResultOk
    }
}

impl IComponentTrait for Processor {
    unsafe fn getControllerClassId(&self, class: *mut TUID) -> tresult {
        unsafe { *class = Controller::CID };
        kResultOk
    }
    unsafe fn setIoMode(&self, _: IoMode) -> tresult {
        kResultOk
    }
    unsafe fn getBusCount(&self, media: MediaType, _: BusDirection) -> i32 {
        i32::from(media == MediaTypes_::kAudio as MediaType)
    }
    unsafe fn getBusInfo(
        &self,
        media: MediaType,
        direction: BusDirection,
        _: i32,
        bus: *mut BusInfo,
    ) -> tresult {
        let bus = unsafe { &mut *bus };
        bus.mediaType = media;
        bus.direction = direction;
        bus.channelCount = 2;
        kResultOk
    }
    unsafe fn getRoutingInfo(&self, _: *mut RoutingInfo, _: *mut RoutingInfo) -> tresult {
        kNotImplemented
    }
    unsafe fn activateBus(&self, _: MediaType, _: BusDirection, _: i32, _: TBool) -> tresult {
        kResultOk
    }
    unsafe fn setActive(&self, _: TBool) -> tresult {
        kResultOk
    }
    unsafe fn setState(&self, state: *mut IBStream) -> tresult {
        let (mut bytes, mut read) = ([0u8; 5], 0);
        unsafe {
            let state = ComRef::from_raw(state).unwrap();
            state.read(bytes.as_mut_ptr().cast(), 5, &mut read);
        }
        let [mode, gain @ ..] = bytes;
        self.mode.store(mode, Ordering::Relaxed);
        self.gain.store(u32::from_le_bytes(gain), Ordering::Relaxed);
        kResultOk
    }
    unsafe fn getState(&self, state: *mut IBStream) -> tresult {
        let mut bytes = vec![self.mode.load(Ordering::Relaxed)];
        bytes.extend(self.gain.load(Ordering::Relaxed).to_le_bytes());
        let state = unsafe { ComRef::from_raw(state) }.unwrap();
        unsafe { state.write(bytes.as_mut_ptr().cast(), 5, null_mut()) }
    }
}

impl IAudioProcessorTrait for Processor {
    unsafe fn setBusArrangements(
        &self,
        _: *mut SpeakerArrangement,
        _: i32,
        _: *mut SpeakerArrangement,
        _: i32,
    ) -> tresult {
        kResultOk
    }
    unsafe fn getBusArrangement(
        &self,
        _: BusDirection,
        _: i32,
        arrangement: *mut SpeakerArrangement,
    ) -> tresult {
        unsafe { *arrangement = SpeakerArr::kStereo };
        kResultOk
    }
    unsafe fn canProcessSampleSize(&self, _: i32) -> tresult {
        kResultOk
    }
    unsafe fn getLatencySamples(&self) -> u32 {
        0
    }
    unsafe fn setupProcessing(&self, _: *mut ProcessSetup) -> tresult {
        kResultOk
    }
    unsafe fn setProcessing(&self, _: TBool) -> tresult {
        kResultOk
    }
    unsafe fn process(&self, data: *mut ProcessData) -> tresult {
        // Plugins print; it must not reach the engine as a frame.
        println!("the test plugin processes a block");
        match self.mode.load(Ordering::Relaxed) {
            CRASHES => std::process::abort(),
            HANGS => loop {
                std::thread::park();
            },
            _ => {}
        }
        unsafe {
            let data = &*data;
            let changes = ComRef::from_raw(data.inputParameterChanges).unwrap();
            for index in 0..changes.getParameterCount() {
                let queue = ComRef::from_raw(changes.getParameterData(index)).unwrap();
                let (mut offset, mut value) = (0, 0.0);
                queue.getPoint(queue.getPointCount() - 1, &mut offset, &mut value);
                self.gain.store((value as f32).to_bits(), Ordering::Relaxed);
            }
            let gain = f32::from_bits(self.gain.load(Ordering::Relaxed));
            let (from, to) = (&*data.inputs, &*data.outputs);
            for channel in 0..2 {
                let from = *from.__field0.channelBuffers32.add(channel);
                let to = *to.__field0.channelBuffers32.add(channel);
                for sample in 0..data.numSamples as usize {
                    *to.add(sample) = *from.add(sample) * gain;
                }
            }
        }
        kResultOk
    }
    unsafe fn getTailSamples(&self) -> u32 {
        0
    }
}

/// Has no window. Being asked for one, it sets the gain to a quarter instead, as a user would in
/// a window: the test needs nobody at the machine.
struct Controller {
    handler: Cell<Option<ComPtr<IComponentHandler>>>,
}

impl Controller {
    const CID: TUID = uid(0x51A2_7C10, 0x11B5_4C0E, 0x9F0D_6E1C, 0x4A6B_0002);
}

impl Class for Controller {
    type Interfaces = (IEditController,);
}

impl IPluginBaseTrait for Controller {
    unsafe fn initialize(&self, _: *mut FUnknown) -> tresult {
        kResultOk
    }
    unsafe fn terminate(&self) -> tresult {
        kResultOk
    }
}

impl IEditControllerTrait for Controller {
    unsafe fn setComponentState(&self, _: *mut IBStream) -> tresult {
        kResultOk
    }
    unsafe fn setState(&self, _: *mut IBStream) -> tresult {
        kResultOk
    }
    unsafe fn getState(&self, _: *mut IBStream) -> tresult {
        kResultOk
    }
    unsafe fn getParameterCount(&self) -> i32 {
        0
    }
    unsafe fn getParameterInfo(&self, _: i32, _: *mut ParameterInfo) -> tresult {
        kInvalidArgument
    }
    unsafe fn getParamStringByValue(&self, _: u32, _: f64, _: *mut String128) -> tresult {
        kNotImplemented
    }
    unsafe fn getParamValueByString(&self, _: u32, _: *mut TChar, _: *mut f64) -> tresult {
        kNotImplemented
    }
    unsafe fn normalizedParamToPlain(&self, _: u32, value: f64) -> f64 {
        value
    }
    unsafe fn plainParamToNormalized(&self, _: u32, value: f64) -> f64 {
        value
    }
    unsafe fn getParamNormalized(&self, _: u32) -> f64 {
        0.0
    }
    unsafe fn setParamNormalized(&self, _: u32, _: f64) -> tresult {
        kResultOk
    }
    unsafe fn setComponentHandler(&self, handler: *mut IComponentHandler) -> tresult {
        let handler = unsafe { ComRef::from_raw(handler) };
        self.handler
            .set(handler.map(|handler| handler.to_com_ptr()));
        kResultOk
    }
    unsafe fn createView(&self, _: *const c_char) -> *mut IPlugView {
        if let Some(handler) = self.handler.take() {
            unsafe {
                handler.beginEdit(0);
                handler.performEdit(0, 0.25);
                handler.endEdit(0);
            }
            self.handler.set(Some(handler));
        }
        null_mut()
    }
}

struct Factory;

impl Class for Factory {
    type Interfaces = (IPluginFactory3,);
}

impl IPluginFactory2Trait for Factory {
    unsafe fn getClassInfo2(&self, index: i32, info: *mut PClassInfo2) -> tresult {
        let info = unsafe { &mut *info };
        (info.cid, info.name, info.category) = {
            let mut first: PClassInfo = unsafe { std::mem::zeroed() };
            unsafe { self.getClassInfo(index, &mut first) };
            (first.cid, first.name, first.category)
        };
        name("StreamGG", &mut info.vendor);
        kResultOk
    }
}

impl IPluginFactory3Trait for Factory {
    unsafe fn getClassInfoUnicode(&self, _: i32, _: *mut PClassInfoW) -> tresult {
        kNotImplemented
    }
    /// Asks the host its name and keeps nothing, as JUCE's plugins do.
    unsafe fn setHostContext(&self, context: *mut FUnknown) -> tresult {
        let context = unsafe { ComRef::from_raw(context) }.unwrap();
        let host = context.cast::<IHostApplication>().unwrap();
        let mut name = [0; 128];
        unsafe { host.getName(&mut name) }
    }
}

impl IPluginFactoryTrait for Factory {
    unsafe fn getFactoryInfo(&self, _: *mut PFactoryInfo) -> tresult {
        kResultOk
    }
    unsafe fn countClasses(&self) -> i32 {
        2
    }
    unsafe fn getClassInfo(&self, index: i32, info: *mut PClassInfo) -> tresult {
        let info = unsafe { &mut *info };
        let (id, category) = match index {
            0 => (Processor::CID, "Audio Module Class"),
            _ => (Controller::CID, "Component Controller Class"),
        };
        info.cid = id;
        name(category, &mut info.category);
        name("Test gain", &mut info.name);
        kResultOk
    }
    unsafe fn createInstance(
        &self,
        class: FIDString,
        interface: FIDString,
        object: *mut *mut c_void,
    ) -> tresult {
        let made = match unsafe { *class.cast::<TUID>() } {
            Processor::CID => ComWrapper::new(Processor {
                mode: AtomicU8::new(0),
                gain: AtomicU32::new(0.5f32.to_bits()),
            })
            .to_com_ptr::<FUnknown>(),
            Controller::CID => ComWrapper::new(Controller {
                handler: Cell::new(None),
            })
            .to_com_ptr::<FUnknown>(),
            _ => None,
        };
        let made = made.unwrap();
        let made = made.as_ptr();
        unsafe { ((*(*made).vtbl).queryInterface)(made, interface.cast(), object) }
    }
}

#[cfg(target_os = "macos")]
#[unsafe(no_mangle)]
extern "C" fn bundleEntry(_: *mut c_void) -> bool {
    true
}

#[unsafe(no_mangle)]
extern "system" fn GetPluginFactory() -> *mut IPluginFactory {
    let factory = ComWrapper::new(Factory).to_com_ptr::<IPluginFactory>();
    factory.unwrap().into_raw()
}
