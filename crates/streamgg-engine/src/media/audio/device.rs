//! The audio devices, through `cpal`: WASAPI on Windows, CoreAudio on macOS.
//!
//! Microphones and line inputs on both, and on Windows what an output device plays (WASAPI
//! loopback: `cpal` records an output device when asked for an input stream on it). What `cpal`
//! does not do goes to the platform module: see `platform::AudioCapture` in `media.rs`.
//!
//! A stream is opened in the device's own format (its sample rate, channel count and sample
//! type): asking CoreAudio for another rate would change the rate of the device for every
//! program. The callbacks convert, into and out of a ring, without a lock or an allocation.

use std::sync::atomic::Ordering;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{ErrorKind, FromSample, SampleFormat, SizedSample};
use serde_json::Value;

use super::super::compose::SourceSpec;
use super::super::{MediaError, media_source, platform};
use super::layout::{self, PAIR, Speakers};
use super::ring::{Reader, Sink, ring_for};
use super::{DEFAULT_DEVICE, Devices};
use crate::{CaptureDevice, ChannelLayout, SourceKind};

/// The settings key of an audio source that names its device.
const DEVICE_KEY: &str = "device_id";

/// Whether a source of `kind` is captured through `cpal` here.
pub(crate) fn captures(kind: SourceKind) -> bool {
    match kind {
        SourceKind::AudioInput => true,
        // `cpal` records an output device on macOS too, but only from macOS 14.6 on; there the
        // desktop's sound is the platform module's to capture.
        SourceKind::AudioOutput => cfg!(windows),
        _ => false,
    }
}

/// The devices a source of `kind` can name: the inputs, or the outputs for a loopback.
fn listed(kind: SourceKind) -> Vec<cpal::Device> {
    let host = cpal::default_host();
    let devices = match kind {
        SourceKind::AudioOutput => host.output_devices(),
        _ => host.input_devices(),
    };
    devices.map(Iterator::collect).unwrap_or_default()
}

/// The id a source's settings name `device` by: the CoreAudio device UID or the WASAPI endpoint
/// id, which is also what the scene collection format stores.
fn id(device: &cpal::Device) -> Option<String> {
    Some(device.id().ok()?.id().to_owned())
}

fn name(device: &cpal::Device) -> Option<String> {
    Some(device.description().ok()?.name().to_owned())
}

/// What a new source of `kind` could capture, the system's default device first. Listing asks
/// for no permission and opens nothing.
pub(crate) fn devices(kind: SourceKind) -> Vec<CaptureDevice> {
    let devices = listed(kind);
    let named = devices.iter().filter_map(|device| {
        Some(CaptureDevice {
            game: false,
            id: id(device)?,
            name: name(device)?,
        })
    });
    let named: Vec<CaptureDevice> = named.collect();
    if named.is_empty() {
        return named;
    }
    let default = CaptureDevice {
        game: false,
        id: DEFAULT_DEVICE.to_owned(),
        // shortcut: the one name here that is not the system's own text, and it is English.
        // Give the UI a label for this id in its catalogue when the device picker shows it.
        name: "Default".to_owned(),
    };
    std::iter::once(default).chain(named).collect()
}

/// The device a source's settings name, or `None` for the system's default device: no
/// `device_id`, or `"default"`.
fn wanted(source: &SourceSpec) -> Option<&str> {
    let wanted = source.settings.get(DEVICE_KEY).and_then(Value::as_str);
    wanted.filter(|wanted| *wanted != DEFAULT_DEVICE)
}

/// Whether `source` records what the monitor output plays on `monitor` (`None` for the default
/// output): a loopback of that very device, which hears StreamGG's own monitor as well. Only
/// Windows' desktop audio is such a loopback; macOS' leaves StreamGG's own sound out (`mac/audio`).
///
/// shortcut: the default output and the same device named by its id do not match, so that case
/// is not caught here (the mixer shows a warning for it); resolve the default when it matters.
pub(crate) fn records_monitor(source: &SourceSpec, monitor: Option<&str>) -> bool {
    let monitor = monitor.filter(|monitor| *monitor != DEFAULT_DEVICE);
    source.kind == SourceKind::AudioOutput && captures(source.kind) && wanted(source) == monitor
}

/// Which of the devices, each with its id and its name, is `wanted`: by id, else by name.
fn position(wanted: &str, devices: &[(Option<String>, Option<String>)]) -> Option<usize> {
    let by_id = devices
        .iter()
        .position(|(id, _)| id.as_deref() == Some(wanted));
    by_id.or_else(|| {
        devices
            .iter()
            .position(|(_, name)| name.as_deref() == Some(wanted))
    })
}

/// The system's default device for a source of `kind`.
fn default_device(kind: SourceKind) -> Option<cpal::Device> {
    let host = cpal::default_host();
    match kind {
        SourceKind::AudioOutput => host.default_output_device(),
        _ => host.default_input_device(),
    }
}

/// The device of `kind` that `wanted` names, or the default device for `None` (or
/// `"default"`). A named device that is not there is an error and never the default device
/// instead: an unplugged USB microphone must not put the built-in one on air. The mixer tries
/// again every two seconds, which finds the device when it is back. Listing the devices takes
/// time, which is why the mixer never calls this on the audio thread.
fn device(kind: SourceKind, wanted: Option<&str>) -> Result<cpal::Device, MediaError> {
    let Some(wanted) = wanted.filter(|wanted| *wanted != DEFAULT_DEVICE) else {
        let none = || MediaError::Capture("there is no audio device".to_owned());
        return default_device(kind).ok_or_else(none);
    };
    let mut devices = listed(kind);
    let keys: Vec<_> = devices
        .iter()
        .map(|device| (id(device), name(device)))
        .collect();
    match position(wanted, &keys) {
        Some(index) => Ok(devices.swap_remove(index)),
        None => Err(MediaError::Capture(format!(
            "the audio device \"{wanted}\" is not there"
        ))),
    }
}

fn failed(what: &'static str) -> impl FnOnce(cpal::Error) -> MediaError {
    move |error| MediaError::Capture(format!("{what}: {error}"))
}

/// What a stream reports while it runs. A glitch or a new route leaves it running; anything
/// else is its end, which the other side of the ring sees.
fn on_error(what: &'static str, sink: &Sink) -> impl FnMut(cpal::Error) + Send + 'static {
    let lost = sink.lost_flag();
    move |error| match error.kind() {
        ErrorKind::Xrun | ErrorKind::DeviceChanged | ErrorKind::RealtimeDenied => {}
        _ => {
            log::warn!("{what} ended: {error}");
            lost.store(true, Ordering::Relaxed);
        }
    }
}

/// An input stream of samples of type `T` that fills `sink`.
fn input<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    mut sink: Sink,
) -> Result<cpal::Stream, cpal::Error>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let (channels, rate) = (usize::from(config.channels).max(1), config.sample_rate);
    let error = on_error("an audio capture", &sink);
    let data = move |samples: &[T], _: &cpal::InputCallbackInfo| {
        sink.write_as(samples, channels, rate, f32::from_sample_);
    };
    device.build_input_stream(config, data, error, None)
}

/// An output stream of samples of type `T` that plays what `reader` has, which is sound for the
/// speakers `held`.
fn output<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    (mut reader, held): (Reader, Speakers),
    error: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<cpal::Stream, cpal::Error>
where
    T: SizedSample + FromSample<f32>,
{
    /// Frames converted at a time, on the stack.
    const CHUNK: usize = 256;
    let channels = usize::from(config.channels).max(1);
    let places = (0..channels).map(|index| layout::source_of(held, channels, index));
    let places: Vec<_> = places.collect();
    let data = move |samples: &mut [T], _: &cpal::OutputCallbackInfo| {
        if held != PAIR {
            // Each speaker the device has plays its own channel; what the device does not have was
            // put on the others by the mixer.
            let width = reader.channels();
            let mut chunk = [0.0f32; CHUNK * layout::MOST];
            for frames in samples.chunks_mut(CHUNK * channels) {
                let chunk = &mut chunk[..frames.len() / channels * width];
                reader.read(chunk);
                let frames = frames.chunks_exact_mut(channels);
                for (frame, sound) in frames.zip(chunk.chunks_exact(width)) {
                    for (sample, from) in frame.iter_mut().zip(&places) {
                        *sample = from.map_or(T::EQUILIBRIUM, |from| T::from_sample_(sound[from]));
                    }
                }
            }
            return;
        }
        let mut stereo = [0.0f32; CHUNK * 2];
        for frames in samples.chunks_mut(CHUNK * channels) {
            let stereo = &mut stereo[..frames.len() / channels * 2];
            reader.read(stereo);
            for (frame, pair) in frames
                .chunks_exact_mut(channels)
                .zip(stereo.as_chunks::<2>().0)
            {
                match frame {
                    [mono] => *mono = T::from_sample_((pair[0] + pair[1]) / 2.0),
                    // The front pair; a surround device's other speakers stay silent.
                    [left, right, others @ ..] => {
                        *left = T::from_sample_(pair[0]);
                        *right = T::from_sample_(pair[1]);
                        others.fill(T::EQUILIBRIUM);
                    }
                    [] => {}
                }
            }
        }
    };
    device.build_output_stream(config, data, error, None)
}

/// The machine's audio devices.
pub(crate) struct System;

impl Devices for System {
    fn capture(&self, source: &SourceSpec, sink: Sink) -> Result<Box<dyn Send>, MediaError> {
        if platform::audio_captures(&source.obs_id) {
            return Ok(Box::new(platform::AudioCapture::start(source, sink)?));
        }
        if source.obs_id == media_source::SOURCE {
            return Ok(Box::new(media_source::Sound::start(source, sink)?));
        }
        let device = device(source.kind, wanted(source))?;
        let supported = match source.kind {
            SourceKind::AudioOutput => device.default_output_config(),
            _ => device.default_input_config(),
        };
        let supported = supported.map_err(failed("the device's format"))?;
        let config = supported.config();
        let stream = match supported.sample_format() {
            SampleFormat::F32 => input::<f32>(&device, config, sink),
            SampleFormat::I16 => input::<i16>(&device, config, sink),
            SampleFormat::I32 => input::<i32>(&device, config, sink),
            other => {
                let message = format!("a device that delivers {other} samples is not read yet");
                return Err(MediaError::Capture(message));
            }
        };
        let stream = stream.map_err(failed("opening the device"))?;
        stream.play().map_err(failed("starting the device"))?;
        Ok(Box::new(stream))
    }

    fn monitor(
        &self,
        wanted: Option<&str>,
        mix: ChannelLayout,
    ) -> Result<(Box<dyn Send>, Sink), MediaError> {
        let device = device(SourceKind::AudioOutput, wanted)?;
        let supported = device.default_output_config();
        let supported = supported.map_err(failed("the output device's format"))?;
        let config = supported.config();
        // shortcut: only the speakers that the mix and the device both have are played on, so a
        // 4.0 mix's back channel is heard in front on a 5.1 device. Give the ring the device's
        // speakers when somebody monitors 4.0 on one.
        let mixed = layout::speakers(mix.encoded());
        let heard = mixed & layout::usual(config.channels.into());
        let held = if heard == PAIR { PAIR } else { mixed };
        let (sink, reader) = ring_for(heard, held, config.sample_rate);
        let reader = (reader, held);
        let error = on_error("the monitor output", &sink);
        let stream = match supported.sample_format() {
            SampleFormat::F32 => output::<f32>(&device, config, reader, error),
            SampleFormat::I16 => output::<i16>(&device, config, reader, error),
            SampleFormat::I32 => output::<i32>(&device, config, reader, error),
            other => {
                let message =
                    format!("an output device that takes {other} samples is not played yet");
                return Err(MediaError::Capture(message));
            }
        };
        let stream = stream.map_err(failed("opening the output device"))?;
        stream
            .play()
            .map_err(failed("starting the output device"))?;
        Ok((Box::new(stream), sink))
    }

    fn route(&self, source: &SourceSpec) -> Option<String> {
        // Only a `cpal` source on the default device: `cpal` does not move an input stream when
        // the system's default input changes. Two property reads, no device is opened.
        let here = !platform::audio_captures(&source.obs_id)
            && source.obs_id != media_source::SOURCE
            && wanted(source).is_none();
        id(&here.then(|| default_device(source.kind))??)
    }
}

#[cfg(test)]
mod tests {
    use std::thread::sleep;
    use std::time::Duration;

    use super::*;

    fn source(settings: Value) -> SourceSpec {
        SourceSpec {
            id: crate::SourceId(1),
            kind: SourceKind::AudioInput,
            obs_id: "coreaudio_input_capture".into(),
            settings: settings.as_object().cloned().unwrap(),
        }
    }

    #[test]
    fn a_named_device_that_is_not_there_is_not_the_default_device() {
        use serde_json::json;

        // Only these mean the default device.
        assert_eq!(wanted(&source(json!({}))), None);
        assert_eq!(wanted(&source(json!({ "device_id": "default" }))), None);
        assert_eq!(
            wanted(&source(json!({ "device_id": "usb-1" }))),
            Some("usb-1")
        );

        let device = |id: &str, name: &str| (Some(id.to_owned()), Some(name.to_owned()));
        let plugged = [
            device("built-in", "MacBook Microphone"),
            device("usb-1", "USB Mic"),
        ];
        // By id first, else by name.
        assert_eq!(position("usb-1", &plugged), Some(1));
        assert_eq!(position("MacBook Microphone", &plugged), Some(0));
        let confusing = [device("a", "b"), device("b", "c")];
        assert_eq!(position("b", &confusing), Some(1));
        // Unplugged: nothing, which `device` makes an error.
        assert_eq!(position("usb-1", &plugged[..1]), None);
        assert_eq!(position("usb-1", &[(None, None)]), None);

        // On this machine: a device nobody has does not open, whatever the default is. Looking
        // for it lists the devices and opens none.
        let missing = source(json!({ "device_id": "streamgg-test-no-such-device" }));
        let error = device_error(&missing);
        assert!(error.contains("is not there"), "{error}");
        // And nothing is watched for it: only a source on the default follows the default.
        assert_eq!(System.route(&missing), None);
    }

    fn device_error(source: &SourceSpec) -> String {
        match super::device(source.kind, super::wanted(source)) {
            Ok(_) => "it opened".to_owned(),
            Err(error) => error.to_string(),
        }
    }

    #[test]
    fn listing_the_devices_opens_none_and_names_each_once() {
        for kind in [SourceKind::AudioInput, SourceKind::AudioOutput] {
            let devices = devices(kind);
            eprintln!("{kind:?}: {} devices", devices.len().saturating_sub(1));
            // A machine without audio hardware lists nothing; with some, the default is first.
            assert!(
                devices
                    .first()
                    .is_none_or(|first| first.id == DEFAULT_DEVICE)
            );
            assert!(devices.iter().all(|device| !device.id.is_empty()));
        }
        assert!(captures(SourceKind::AudioInput));
        assert_eq!(captures(SourceKind::AudioOutput), cfg!(windows));
        assert!(!captures(SourceKind::AppAudio));
    }

    /// Plays 100 ms of silence on the default output and checks that the device took it.
    #[test]
    #[ignore = "opens the default output device; run it by hand on a machine that has one"]
    fn the_monitor_output_plays_what_is_written_to_its_ring() {
        let (stream, mut sink) = System
            .monitor(None, ChannelLayout::Stereo)
            .expect("an output device");
        // More than the reader's cushion, so that it starts reading.
        sink.write(&[0.0; 9600], 2, super::super::RATE);
        let written = sink.held();
        eprintln!(
            "100 ms of silence are {} frames for the device",
            written / 2
        );
        assert!(written > 0);
        sleep(Duration::from_millis(300));
        assert!(sink.held() < written, "the device's callback read nothing");
        assert!(!sink.lost());
        drop(stream);
    }
}
