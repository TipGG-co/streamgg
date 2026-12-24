//! Asks macOS for the camera or the microphone when the user adds a source that needs it.
//!
//! The engine never asks: a capture that is not allowed comes to nothing and is tried again
//! every two seconds, so the source starts by itself once the user has answered. Asking belongs
//! here, at the moment a camera, capture card or audio input source is created or changed, while
//! someone is there to answer. Without it the camera's status would stay "not determined" for
//! ever, and the microphone's prompt would come whenever the audio engine first opens the device.
//!
//! One of the modules CLAUDE.md allows `unsafe` in:
//! AVFoundation is loaded on first use and reached through the Objective-C runtime, and the
//! completion handler is a block laid out by hand, because the shell has no crate for blocks.
//!
//! Nothing is asked in a test: asking shows a prompt. A test reads what would have been asked
//! from [`Asked`].
// The prompt itself is not compiled into a test.
#![cfg_attr(test, allow(dead_code))]

use std::ffi::{CStr, c_char, c_int, c_void};

use gpui::App;
#[cfg(test)]
use gpui::Global;
use objc2::runtime::{AnyClass, AnyObject, Bool};
use objc2::{Encoding, RefEncode, msg_send};
use streamgg_engine::SourceKind;

/// What the user is asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Media {
    Camera,
    Microphone,
}

/// What a source of `kind` needs the user's permission for. The audio of the desktop and of
/// applications is captured with the screen recording permission, which the system asks for
/// itself.
pub fn needed(kind: SourceKind) -> Option<Media> {
    match kind {
        SourceKind::Camera | SourceKind::CaptureCard => Some(Media::Camera),
        SourceKind::AudioInput => Some(Media::Microphone),
        _ => None,
    }
}

/// Asks for what a source of `kind` needs, if the user was never asked. Returns at once: the
/// prompt is shown from the main thread later, and its answer is only logged.
pub fn request_for(cx: &mut App, kind: SourceKind) {
    request_for_all(cx, [kind]);
}

/// [`request_for`] for every source of a collection, asking for each media once. A collection
/// loaded at start-up or on a switch may hold a camera the user was never asked for (or that
/// macOS forgot the answer for, as it does for every new build of an ad-hoc signed app).
pub fn request_for_all(cx: &mut App, kinds: impl IntoIterator<Item = SourceKind>) {
    let mut asked = Vec::new();
    for media in kinds.into_iter().filter_map(needed) {
        if asked.contains(&media) {
            continue;
        }
        asked.push(media);
        // The UI thread is the main thread; deferred, so the caller returns before the prompt.
        #[cfg(not(test))]
        cx.defer(move |_| request(media));
        #[cfg(test)]
        cx.default_global::<Asked>().0.push(media);
    }
}

/// What [`request_for_all`] would have asked for, in a test.
#[cfg(test)]
#[derive(Default)]
pub struct Asked(pub Vec<Media>);

#[cfg(test)]
impl Global for Asked {}

impl Media {
    fn name(self) -> &'static str {
        match self {
            Self::Camera => "camera",
            Self::Microphone => "microphone",
        }
    }

    /// The name of the `AVMediaType` constant.
    fn media_type(self) -> &'static CStr {
        match self {
            Self::Camera => c"AVMediaTypeVideo",
            Self::Microphone => c"AVMediaTypeAudio",
        }
    }

    /// The key of `Info.plist` with what the prompt says.
    fn usage_key(self) -> &'static CStr {
        match self {
            Self::Camera => c"NSCameraUsageDescription",
            Self::Microphone => c"NSMicrophoneUsageDescription",
        }
    }

    fn answer(self) -> *const Answer {
        match self {
            Self::Camera => &raw const CAMERA_ANSWER,
            Self::Microphone => &raw const MICROPHONE_ANSWER,
        }
    }
}

/// `AVAuthorizationStatusNotDetermined`: the user was not asked yet.
const NOT_DETERMINED: isize = 0;
/// `RTLD_LAZY` of `<dlfcn.h>`.
const LAZY: c_int = 1;
/// `BLOCK_IS_GLOBAL` of the blocks ABI: the block is static data, never copied or freed.
const GLOBAL: c_int = 1 << 28;

/// A block that captures nothing, as the compiler lays out `^(BOOL granted) { ... }`: the
/// `Block_literal_1` of the blocks ABI with [`GLOBAL`] set.
#[repr(C)]
struct Answer {
    isa: *const c_void,
    flags: c_int,
    reserved: c_int,
    invoke: extern "C" fn(*const Answer, Bool),
    descriptor: *const Descriptor,
}

/// `Block_descriptor_1`.
#[repr(C)]
struct Descriptor {
    reserved: usize,
    size: usize,
}

// SAFETY: immutable static data; the pointers in it are to other statics.
unsafe impl Sync for Answer {}

// SAFETY: a pointer to a block is what Objective-C encodes as `@?`.
unsafe impl RefEncode for Answer {
    const ENCODING_REF: Encoding = Encoding::Block;
}

// SAFETY: the declarations of `<dlfcn.h>` and `<Block.h>`, in libSystem.
unsafe extern "C" {
    fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    /// The class of a global block.
    #[link_name = "_NSConcreteGlobalBlock"]
    static GLOBAL_BLOCK: [*const c_void; 32];
}

static DESCRIPTOR: Descriptor = Descriptor {
    reserved: 0,
    size: size_of::<Answer>(),
};

const fn answer(invoke: extern "C" fn(*const Answer, Bool)) -> Answer {
    Answer {
        isa: (&raw const GLOBAL_BLOCK).cast(),
        flags: GLOBAL,
        reserved: 0,
        invoke,
        descriptor: &raw const DESCRIPTOR,
    }
}

static CAMERA_ANSWER: Answer = answer(camera_answered);
static MICROPHONE_ANSWER: Answer = answer(microphone_answered);

/// Called by AVFoundation on a queue of its own once the user has answered.
extern "C" fn camera_answered(_block: *const Answer, granted: Bool) {
    answered(Media::Camera, granted.as_bool());
}

extern "C" fn microphone_answered(_block: *const Answer, granted: Bool) {
    answered(Media::Microphone, granted.as_bool());
}

/// Nothing to do but say so: the engine's next try starts the capture.
fn answered(media: Media, granted: bool) {
    let answer = if granted { "allowed" } else { "refused" };
    log::info!("the user {answer} the {}", media.name());
}

/// Shows the system's prompt for `media` if the user was never asked. Main thread; returns
/// before the user answers.
fn request(media: Media) {
    let framework = c"/System/Library/Frameworks/AVFoundation.framework/AVFoundation";
    // SAFETY: the path and the names are C strings. Loading a system framework runs no code of
    // ours, and it is never unloaded, so its classes and constants stay valid; an
    // `AVMediaType` symbol is a pointer to an `NSString`. Every message is one its class
    // declares, with the argument and return types it declares (the test below checks the two
    // of `AVCaptureDevice` against the runtime). The handler is a static block.
    unsafe {
        let handle = dlopen(framework.as_ptr(), LAZY);
        if handle.is_null() {
            return;
        }
        let media_type = dlsym(handle, media.media_type().as_ptr()).cast::<*const AnyObject>();
        let Some(media_type) = media_type.as_ref().and_then(|constant| constant.as_ref()) else {
            return;
        };
        let (Some(device), Some(bundle), Some(string)) = (
            AnyClass::get(c"AVCaptureDevice"),
            AnyClass::get(c"NSBundle"),
            AnyClass::get(c"NSString"),
        ) else {
            return;
        };
        let status: isize = msg_send![device, authorizationStatusForMediaType: media_type];
        if status != NOT_DETERMINED {
            return;
        }
        // The system ends a process that asks without saying what for. The bundled app says
        // it in `Info.plist`; a binary that has none (run outside its bundle) does not ask.
        let key: *const AnyObject =
            msg_send![string, stringWithUTF8String: media.usage_key().as_ptr()];
        let main: *const AnyObject = msg_send![bundle, mainBundle];
        let usage: *const AnyObject = match (main.as_ref(), key.as_ref()) {
            (Some(main), Some(key)) => msg_send![main, objectForInfoDictionaryKey: key],
            _ => std::ptr::null(),
        };
        if usage.is_null() {
            log::warn!(
                "the {} is not asked for: no usage description",
                media.name()
            );
            return;
        }
        let _: () = msg_send![
            device,
            requestAccessForMediaType: media_type,
            completionHandler: media.answer(),
        ];
    }
}

#[cfg(test)]
mod tests {
    use objc2::sel;

    use super::*;

    #[test]
    fn only_cameras_and_microphones_are_asked_for() {
        assert_eq!(needed(SourceKind::Camera), Some(Media::Camera));
        assert_eq!(needed(SourceKind::CaptureCard), Some(Media::Camera));
        assert_eq!(needed(SourceKind::AudioInput), Some(Media::Microphone));
        for kind in [
            SourceKind::Display,
            SourceKind::Window,
            SourceKind::Image,
            SourceKind::Media,
            SourceKind::AudioOutput,
            SourceKind::AppAudio,
            SourceKind::Color,
        ] {
            assert_eq!(needed(kind), None, "{kind:?}");
        }
    }

    /// The handler is a block the runtime takes, and calling it reaches the function.
    #[test]
    fn the_answer_is_a_global_block() {
        // SAFETY: the declaration of `<Block.h>`; copying a global block returns it.
        unsafe extern "C" {
            fn _Block_copy(block: *const c_void) -> *const c_void;
        }
        for media in [Media::Camera, Media::Microphone] {
            let block = media.answer();
            // SAFETY: a static block of the layout the runtime reads.
            let copy = unsafe { _Block_copy(block.cast()) };
            assert_eq!(copy, block.cast());
            // SAFETY: as above; this is how the block is called.
            unsafe { ((*block).invoke)(block, Bool::YES) };
        }
    }

    /// The messages that cannot be sent in a test (they would ask) have the types sent here.
    /// Nothing is asked and no device is touched: only the method list of the class is read.
    #[test]
    fn the_messages_to_the_capture_device_have_the_types_the_runtime_declares() {
        let framework = c"/System/Library/Frameworks/AVFoundation.framework/AVFoundation";
        // SAFETY: as in `request`.
        assert!(!unsafe { dlopen(framework.as_ptr(), LAZY) }.is_null());
        let device = AnyClass::get(c"AVCaptureDevice").expect("AVFoundation has the class");
        let class_methods = device.metaclass();
        class_methods
            .verify_sel::<(&AnyObject,), isize>(sel!(authorizationStatusForMediaType:))
            .expect("the status");
        class_methods
            .verify_sel::<(&AnyObject, *const Answer), ()>(sel!(
                requestAccessForMediaType:completionHandler:
            ))
            .expect("the request");
    }
}
