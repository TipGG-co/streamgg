//! What a VST3 host has to be for its plugin: the COM objects a plugin calls. All of it runs in
//! the host process only.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_void};
use std::ptr::null_mut;
use std::sync::{Arc, Mutex};

use vst3::Steinberg::Vst::*;
use vst3::Steinberg::*;
use vst3::{Class, ComPtr, ComWrapper, Interface};

use super::lock;

/// A null-terminated name in the fixed-size field of a plugin's struct.
pub(super) fn text(field: &[c_char]) -> String {
    let bytes = field.iter().take_while(|byte| **byte != 0);
    String::from_utf8_lossy(&bytes.map(|byte| *byte as u8).collect::<Vec<_>>()).into_owned()
}

pub(super) fn bytes_of(id: &TUID) -> [u8; 16] {
    id.map(|byte| byte as u8)
}

/// The host as a plugin sees it, which also makes the messages its two halves send each other.
pub(super) struct Application;

impl Class for Application {
    type Interfaces = (IHostApplication,);
}

impl IHostApplicationTrait for Application {
    unsafe fn getName(&self, name: *mut String128) -> tresult {
        if name.is_null() {
            return kInvalidArgument;
        }
        let mut text = [0; 128];
        for (unit, letter) in text.iter_mut().zip("StreamGG".encode_utf16()) {
            *unit = letter as TChar;
        }
        // SAFETY: the plugin gives room for a `String128`.
        unsafe { name.write(text) };
        kResultOk
    }

    unsafe fn createInstance(
        &self,
        class: *mut TUID,
        _interface: *mut TUID,
        object: *mut *mut c_void,
    ) -> tresult {
        if class.is_null() || object.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: the plugin gives an id and room for a pointer; the object is handed over with
        // the one reference `into_raw` keeps.
        unsafe {
            object.write(null_mut());
            let made: *mut c_void = if *class == IMessage_iid {
                handed_over::<_, IMessage>(Message::default())
            } else if *class == IAttributeList_iid {
                handed_over::<_, IAttributeList>(Attributes::default())
            } else {
                return kNotImplemented;
            };
            object.write(made);
        }
        kResultOk
    }
}

fn handed_over<C: Class + 'static, I: Interface>(object: C) -> *mut c_void
where
    C::Interfaces: vst3::com_scrape_types::MakeHeader<C, vst3::com_scrape_types::ComWrapper<C>>,
{
    let pointer = ComWrapper::new(object).to_com_ptr::<I>();
    pointer.map_or(null_mut(), |pointer| pointer.into_raw().cast())
}

struct Message {
    id: RefCell<CString>,
    attributes: ComPtr<IAttributeList>,
}

impl Default for Message {
    fn default() -> Self {
        let attributes = ComWrapper::new(Attributes::default());
        Self {
            id: RefCell::default(),
            attributes: attributes.to_com_ptr().expect("its own interface"),
        }
    }
}

impl Class for Message {
    type Interfaces = (IMessage,);
}

impl IMessageTrait for Message {
    unsafe fn getMessageID(&self) -> FIDString {
        self.id.borrow().as_ptr()
    }

    unsafe fn setMessageID(&self, id: FIDString) {
        if !id.is_null() {
            // SAFETY: a null-terminated string, copied before this returns.
            *self.id.borrow_mut() = unsafe { CStr::from_ptr(id) }.to_owned();
        }
    }

    unsafe fn getAttributes(&self) -> *mut IAttributeList {
        self.attributes.as_ptr()
    }
}

enum Attribute {
    Int(i64),
    Float(f64),
    /// With its terminating null.
    String(Vec<TChar>),
    Binary(Vec<u8>),
}

#[derive(Default)]
struct Attributes(RefCell<HashMap<CString, Attribute>>);

impl Attributes {
    /// # Safety
    /// `id` is null or a null-terminated string.
    unsafe fn set(&self, id: IAttrID, value: Attribute) -> tresult {
        if id.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: as the caller says.
        let id = unsafe { CStr::from_ptr(id) }.to_owned();
        self.0.borrow_mut().insert(id, value);
        kResultOk
    }

    /// # Safety
    /// `id` is null or a null-terminated string.
    unsafe fn get(&self, id: IAttrID, take: impl FnOnce(&Attribute) -> bool) -> tresult {
        if id.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: as the caller says.
        let id = unsafe { CStr::from_ptr(id) };
        match self.0.borrow().get(id) {
            Some(value) if take(value) => kResultOk,
            _ => kResultFalse,
        }
    }
}

impl Class for Attributes {
    type Interfaces = (IAttributeList,);
}

// SAFETY (of every block below): the plugin passes null-terminated names, room for the value it
// asks for, and buffers of the size it says; null pointers are refused.
impl IAttributeListTrait for Attributes {
    unsafe fn setInt(&self, id: IAttrID, value: i64) -> tresult {
        unsafe { self.set(id, Attribute::Int(value)) }
    }

    unsafe fn getInt(&self, id: IAttrID, value: *mut i64) -> tresult {
        unsafe {
            self.get(id, |known| match known {
                Attribute::Int(known) if !value.is_null() => {
                    value.write(*known);
                    true
                }
                _ => false,
            })
        }
    }

    unsafe fn setFloat(&self, id: IAttrID, value: f64) -> tresult {
        unsafe { self.set(id, Attribute::Float(value)) }
    }

    unsafe fn getFloat(&self, id: IAttrID, value: *mut f64) -> tresult {
        unsafe {
            self.get(id, |known| match known {
                Attribute::Float(known) if !value.is_null() => {
                    value.write(*known);
                    true
                }
                _ => false,
            })
        }
    }

    unsafe fn setString(&self, id: IAttrID, string: *const TChar) -> tresult {
        if string.is_null() {
            return kInvalidArgument;
        }
        unsafe {
            let length = (0..).take_while(|at| *string.add(*at) != 0).count();
            let text = std::slice::from_raw_parts(string, length + 1);
            self.set(id, Attribute::String(text.to_vec()))
        }
    }

    unsafe fn getString(&self, id: IAttrID, string: *mut TChar, bytes: u32) -> tresult {
        let room = bytes as usize / size_of::<TChar>();
        unsafe {
            self.get(id, |known| match known {
                Attribute::String(known) if !string.is_null() && room > 0 => {
                    let length = known.len().min(room);
                    string.copy_from_nonoverlapping(known.as_ptr(), length);
                    // Cut off, it still ends.
                    string.add(length - 1).write(0);
                    true
                }
                _ => false,
            })
        }
    }

    unsafe fn setBinary(&self, id: IAttrID, data: *const c_void, bytes: u32) -> tresult {
        if data.is_null() && bytes > 0 {
            return kInvalidArgument;
        }
        let copied = if bytes == 0 {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(data.cast::<u8>(), bytes as usize) }.to_vec()
        };
        unsafe { self.set(id, Attribute::Binary(copied)) }
    }

    unsafe fn getBinary(&self, id: IAttrID, data: *mut *const c_void, bytes: *mut u32) -> tresult {
        unsafe {
            self.get(id, |known| match known {
                Attribute::Binary(known) if !data.is_null() && !bytes.is_null() => {
                    data.write(known.as_ptr().cast());
                    bytes.write(known.len() as u32);
                    true
                }
                _ => false,
            })
        }
    }
}

/// A stream in memory: what a plugin's state is written to and read from.
#[derive(Default)]
pub(super) struct Stream {
    pub bytes: RefCell<Vec<u8>>,
    at: Cell<usize>,
}

impl Stream {
    pub(super) fn new(bytes: &[u8]) -> ComWrapper<Self> {
        ComWrapper::new(Self {
            bytes: RefCell::new(bytes.to_vec()),
            at: Cell::new(0),
        })
    }
}

impl Class for Stream {
    type Interfaces = (IBStream,);
}

impl IBStreamTrait for Stream {
    unsafe fn read(&self, buffer: *mut c_void, wanted: i32, read: *mut i32) -> tresult {
        let bytes = self.bytes.borrow();
        let rest = bytes.get(self.at.get()..).unwrap_or_default();
        let count = rest.len().min(wanted.max(0) as usize);
        if buffer.is_null() && count > 0 {
            return kInvalidArgument;
        }
        // SAFETY: the plugin's buffer has room for `wanted` bytes; `read` may be null.
        unsafe {
            if count > 0 {
                buffer
                    .cast::<u8>()
                    .copy_from_nonoverlapping(rest.as_ptr(), count);
            }
            if !read.is_null() {
                read.write(count as i32);
            }
        }
        self.at.set(self.at.get() + count);
        kResultOk
    }

    unsafe fn write(&self, buffer: *mut c_void, count: i32, written: *mut i32) -> tresult {
        let count = count.max(0) as usize;
        if buffer.is_null() && count > 0 {
            return kInvalidArgument;
        }
        let (at, mut bytes) = (self.at.get(), self.bytes.borrow_mut());
        if bytes.len() < at + count {
            bytes.resize(at + count, 0);
        }
        // SAFETY: the plugin's buffer holds `count` bytes; `written` may be null.
        unsafe {
            if count > 0 {
                let from = std::slice::from_raw_parts(buffer.cast::<u8>(), count);
                bytes[at..at + count].copy_from_slice(from);
            }
            if !written.is_null() {
                written.write(count as i32);
            }
        }
        self.at.set(at + count);
        kResultOk
    }

    unsafe fn seek(&self, offset: i64, mode: i32, result: *mut i64) -> tresult {
        let length = self.bytes.borrow().len();
        let from = match mode {
            0 => 0,
            1 => self.at.get(),
            2 => length,
            _ => return kInvalidArgument,
        };
        // Never past the end: a write there would have to make up what is in between.
        let at = (from as i64).saturating_add(offset).clamp(0, length as i64);
        self.at.set(at as usize);
        if !result.is_null() {
            // SAFETY: the plugin gives room for the position.
            unsafe { result.write(at) };
        }
        kResultOk
    }

    unsafe fn tell(&self, at: *mut i64) -> tresult {
        if at.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: the plugin gives room for the position.
        unsafe { at.write(self.at.get() as i64) };
        kResultOk
    }
}

/// The parameters that change in one block, in either direction.
#[derive(Default)]
pub(super) struct Changes(RefCell<Vec<ComPtr<IParamValueQueue>>>);

impl Changes {
    pub(super) fn new(values: &[(ParamID, ParamValue)]) -> ComWrapper<Self> {
        let changes = Self::default();
        for (id, value) in values {
            let queue = changes.queue(*id).1;
            // SAFETY: a queue of ours; the index it would write is not asked for.
            unsafe { queue.addPoint(0, *value, null_mut()) };
        }
        ComWrapper::new(changes)
    }

    /// The queue of a parameter and where it is in the list, made when there is none.
    fn queue(&self, id: ParamID) -> (usize, ComPtr<IParamValueQueue>) {
        let mut queues = self.0.borrow_mut();
        // SAFETY: the queues are ours.
        let known = queues
            .iter()
            .position(|queue| unsafe { queue.getParameterId() } == id);
        let at = known.unwrap_or_else(|| {
            let queue = ComWrapper::new(Queue {
                id,
                points: RefCell::default(),
            });
            queues.push(queue.to_com_ptr().expect("its own interface"));
            queues.len() - 1
        });
        (at, queues[at].clone())
    }

    /// The last value of every parameter.
    pub(super) fn last(&self) -> Vec<(ParamID, ParamValue)> {
        let queues = self.0.borrow();
        let last = queues.iter().filter_map(|queue| {
            let (mut offset, mut value) = (0, 0.0);
            // SAFETY: a queue of ours, with room for what it writes.
            unsafe {
                let got = queue.getPoint(queue.getPointCount() - 1, &mut offset, &mut value);
                (got == kResultOk).then(|| (queue.getParameterId(), value))
            }
        });
        last.collect()
    }
}

impl Class for Changes {
    type Interfaces = (IParameterChanges,);
}

impl IParameterChangesTrait for Changes {
    unsafe fn getParameterCount(&self) -> i32 {
        self.0.borrow().len() as i32
    }

    unsafe fn getParameterData(&self, index: i32) -> *mut IParamValueQueue {
        let queues = self.0.borrow();
        let queue = usize::try_from(index).ok().and_then(|at| queues.get(at));
        queue.map_or(null_mut(), ComPtr::as_ptr)
    }

    unsafe fn addParameterData(
        &self,
        id: *const ParamID,
        index: *mut i32,
    ) -> *mut IParamValueQueue {
        if id.is_null() {
            return null_mut();
        }
        // SAFETY: the plugin gives the id and, or null, room for the index. The pointer stays
        // valid with the list, which keeps the queue.
        unsafe {
            let (at, queue) = self.queue(*id);
            if !index.is_null() {
                index.write(at as i32);
            }
            queue.as_ptr()
        }
    }
}

struct Queue {
    id: ParamID,
    points: RefCell<Vec<(i32, ParamValue)>>,
}

impl Class for Queue {
    type Interfaces = (IParamValueQueue,);
}

impl IParamValueQueueTrait for Queue {
    unsafe fn getParameterId(&self) -> ParamID {
        self.id
    }

    unsafe fn getPointCount(&self) -> i32 {
        self.points.borrow().len() as i32
    }

    unsafe fn getPoint(&self, index: i32, offset: *mut i32, value: *mut ParamValue) -> tresult {
        let points = self.points.borrow();
        let point = usize::try_from(index).ok().and_then(|at| points.get(at));
        let Some(point) = point.filter(|_| !offset.is_null() && !value.is_null()) else {
            return kInvalidArgument;
        };
        // SAFETY: the caller gives room for both.
        unsafe {
            offset.write(point.0);
            value.write(point.1);
        }
        kResultOk
    }

    unsafe fn addPoint(&self, offset: i32, value: ParamValue, index: *mut i32) -> tresult {
        let mut points = self.points.borrow_mut();
        points.push((offset, value));
        if !index.is_null() {
            // SAFETY: the caller gives room for the index.
            unsafe { index.write(points.len() as i32 - 1) };
        }
        kResultOk
    }
}

/// What the plugin's editor tells the host.
pub(super) enum Said {
    /// A setting changed that the state has.
    Edited,
    /// `restartComponent`, with its flags.
    Restart(i32),
}

/// The parameters the editor moved and the processor has not heard of yet.
pub(super) type Edits = Arc<Mutex<Vec<(ParamID, ParamValue)>>>;

/// Hears the plugin's editor. A plugin may call it from a thread it should not, so it touches
/// nothing but [`Edits`] and hands the rest on through `say`.
pub(super) struct Handler {
    pub edits: Edits,
    pub say: fn(Said),
}

impl Class for Handler {
    type Interfaces = (IComponentHandler, IComponentHandler2);
}

impl IComponentHandlerTrait for Handler {
    unsafe fn beginEdit(&self, _id: ParamID) -> tresult {
        kResultOk
    }

    unsafe fn performEdit(&self, id: ParamID, value: ParamValue) -> tresult {
        lock(&self.edits).push((id, value));
        (self.say)(Said::Edited);
        kResultOk
    }

    unsafe fn endEdit(&self, _id: ParamID) -> tresult {
        kResultOk
    }

    unsafe fn restartComponent(&self, flags: i32) -> tresult {
        (self.say)(Said::Restart(flags));
        kResultOk
    }
}

impl IComponentHandler2Trait for Handler {
    unsafe fn setDirty(&self, _dirty: TBool) -> tresult {
        (self.say)(Said::Edited);
        kResultOk
    }

    unsafe fn requestOpenEditor(&self, _name: FIDString) -> tresult {
        // The window opens when the user asks StreamGG for it.
        kResultFalse
    }

    unsafe fn startGroupEdit(&self) -> tresult {
        kResultOk
    }

    unsafe fn finishGroupEdit(&self) -> tresult {
        kResultOk
    }
}

/// The frame of the plugin's window: the plugin asks it for another size.
pub(super) struct Frame {
    pub resize: fn(*mut IPlugView, ViewRect) -> tresult,
}

impl Class for Frame {
    type Interfaces = (IPlugFrame,);
}

impl IPlugFrameTrait for Frame {
    unsafe fn resizeView(&self, view: *mut IPlugView, size: *mut ViewRect) -> tresult {
        if view.is_null() || size.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: the plugin gives the size it asks for.
        (self.resize)(view, unsafe { *size })
    }
}
