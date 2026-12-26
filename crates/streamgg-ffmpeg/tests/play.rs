//! Plays media files made for the test: an MP4 with H.264 and AAC and an animated GIF from the
//! system's encoders (`fixtures/make_media.swift`, macOS only), and a WAV written here. Nothing is
//! downloaded.
//!
//! The movie: 640x360 at 30 fps, second n red, green, blue, red, ...; a 1 kHz tone during every
//! green second and silence otherwise.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use streamgg_ffmpeg::{AudioFrame, Decoded, Demuxer, ErrorKind, Player, PlayerOptions, VideoFrame};

const SECOND: i64 = 1_000_000_000;
/// BGRA.
const RED: [u8; 4] = [0, 0, 255, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const BLUE: [u8; 4] = [255, 0, 0, 255];
const WHITE: [u8; 4] = [255; 4];

/// A folder for this run's files, removed when the process ends normally... or left in the
/// temporary folder, which the system cleans.
fn folder() -> &'static Path {
    static FOLDER: OnceLock<PathBuf> = OnceLock::new();
    FOLDER.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("streamgg-play-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    })
}

/// Runs the fixture script; `None` where there is no Swift (not macOS).
fn make(what: &str, name: &str, extra: &[&str]) -> Option<PathBuf> {
    // One script run at a time: each compiles the script, and two at once only wait longer.
    static RUNNING: Mutex<()> = Mutex::new(());
    let _one = RUNNING.lock().unwrap_or_else(|error| error.into_inner());
    let out = folder().join(name);
    if out.is_file() {
        return Some(out);
    }
    if !cfg!(target_os = "macos") {
        return None;
    }
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/make_media.swift");
    let status = std::process::Command::new("swift")
        .arg(script)
        .arg(what)
        .arg(&out)
        .args(extra)
        .stderr(std::process::Stdio::null())
        .status()
        .expect("swift runs");
    assert!(status.success(), "make_media.swift {what} failed");
    Some(out)
}

fn movie() -> Option<PathBuf> {
    make("movie", "movie.mp4", &["3"])
}

/// A WAV of `seconds` of a 1 kHz tone at 44.1 kHz, mono, 16 bits.
fn wav(seconds: u32) -> PathBuf {
    let rate = 44_100u32;
    let samples = (0..rate * seconds).map(|n| {
        let phase = std::f64::consts::TAU * 1000.0 * f64::from(n) / f64::from(rate);
        (phase.sin() * 16_000.0) as i16
    });
    write_wav(&format!("tone-{seconds}.wav"), rate, 1, samples.collect())
}

/// A WAV of interleaved 16-bit `samples`.
fn write_wav(name: &str, rate: u32, channels: u16, samples: Vec<i16>) -> PathBuf {
    let out = folder().join(name);
    let frame = channels * 2;
    let data = (samples.len() * 2) as u32;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes()); // PCM
    bytes.extend_from_slice(&channels.to_le_bytes());
    bytes.extend_from_slice(&rate.to_le_bytes());
    bytes.extend_from_slice(&(rate * u32::from(frame)).to_le_bytes());
    bytes.extend_from_slice(&frame.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data.to_le_bytes());
    samples
        .iter()
        .for_each(|sample| bytes.extend_from_slice(&sample.to_le_bytes()));
    std::fs::write(&out, bytes).unwrap();
    out
}

fn open(path: &Path, hardware: bool) -> Demuxer {
    let path = path.to_str().unwrap();
    Demuxer::open(path, hardware, Arc::new(AtomicBool::new(false))).expect("the file opens")
}

/// The pixel in the middle of a software frame.
fn middle(frame: &VideoFrame) -> [u8; 4] {
    let bgra = frame.bgra().expect("a frame in system memory");
    let at = (bgra.height as usize / 2) * bgra.stride + (bgra.width as usize / 2) * 4;
    bgra.data[at..at + 4].try_into().unwrap()
}

/// Within what H.264 does to a flat colour.
fn close(pixel: [u8; 4], expected: [u8; 4]) -> bool {
    pixel
        .iter()
        .zip(expected)
        .all(|(got, want)| got.abs_diff(want) <= 24)
}

/// Everything the file holds, in order.
fn decode_all(demuxer: &mut Demuxer) -> (Vec<VideoFrame>, Vec<AudioFrame>) {
    let (mut video, mut audio) = (Vec::new(), Vec::new());
    while let Some(decoded) = demuxer.decode_next().expect("the file decodes") {
        match decoded {
            Decoded::Video(frame) => video.push(frame),
            Decoded::Audio(frame) => audio.push(frame),
        }
    }
    (video, audio)
}

/// The media time of the first sample louder than a quarter of full scale.
fn tone_starts(audio: &[AudioFrame]) -> Option<i64> {
    audio.iter().find_map(|frame| {
        let at = frame
            .samples
            .iter()
            .position(|sample| sample.abs() > 0.25)?;
        Some(frame.pts_nanos + (at / 2) as i64 * SECOND / 48_000)
    })
}

#[test]
fn a_movie_decodes_with_its_pictures_in_order_and_its_sound_at_48_khz_stereo() {
    let Some(movie) = movie() else {
        println!("no Swift to make the movie with: skipped");
        return;
    };
    let mut demuxer = open(&movie, false);
    let info = demuxer.info();
    assert_eq!(info.video, Some((640, 360)));
    assert!(info.audio);
    let duration = info.duration_nanos.expect("an MP4 says how long it is");
    assert!((duration - 3 * SECOND).abs() < SECOND / 10, "{duration}");

    let (video, audio) = decode_all(&mut demuxer);
    assert_eq!(video.len(), 90);
    let step = SECOND / 30;
    for (index, frame) in video.iter().enumerate() {
        assert!((frame.pts_nanos - index as i64 * step).abs() < SECOND / 1000);
        assert_eq!(frame.size(), (640, 360));
        assert!(frame.pixel_buffer().is_none());
    }
    for (at, color) in [(15, RED), (45, GREEN), (75, BLUE)] {
        let pixel = middle(&video[at]);
        assert!(close(pixel, color), "frame {at} is {pixel:?}");
    }

    // 48 kHz stereo, both sides the same, from 0 to 3 s without gaps.
    assert!(audio.first().unwrap().pts_nanos.abs() < SECOND / 100);
    let frames: usize = audio.iter().map(|frame| frame.samples.len() / 2).sum();
    assert!(frames.abs_diff(3 * 48_000) < 2048, "{frames} frames");
    for pair in audio.windows(2) {
        assert!((pair[1].pts_nanos - pair[0].end_nanos()).abs() < SECOND / 1000);
    }
    assert!(audio.iter().all(|frame| {
        frame
            .samples
            .as_chunks::<2>()
            .0
            .iter()
            .all(|[left, right]| (left - right).abs() < 1e-4)
    }));
    let tone = tone_starts(&audio).expect("the tone is there");
    assert!(
        (tone - SECOND).abs() < SECOND / 200,
        "the tone starts at {tone} ns"
    );
}

#[test]
fn the_hardware_decodes_h264_into_pixel_buffers() {
    let Some(movie) = movie() else {
        return;
    };
    let mut demuxer = open(&movie, true);
    let (video, _) = decode_all(&mut demuxer);
    assert_eq!(video.len(), 90);
    #[cfg(target_os = "macos")]
    {
        assert!(video.iter().all(|frame| frame.pixel_buffer().is_some()));
        assert!(video.iter().all(|frame| frame.bgra().is_none()));
        // VideoToolbox turned the stream's limited-range YUV into the right colours.
        for (at, color) in [(15, RED), (45, GREEN), (75, BLUE)] {
            let pixel = corevideo::middle(&video[at]);
            assert!(close(pixel, color), "frame {at} is {pixel:?}");
        }
    }
}

/// Reads a pixel of a hardware frame, for the test only: the engine draws it without a copy.
#[cfg(target_os = "macos")]
mod corevideo {
    use std::ffi::c_void;

    use streamgg_ffmpeg::VideoFrame;

    #[link(name = "CoreVideo", kind = "framework")]
    unsafe extern "C" {
        fn CVPixelBufferLockBaseAddress(buffer: *mut c_void, flags: u64) -> i32;
        fn CVPixelBufferUnlockBaseAddress(buffer: *mut c_void, flags: u64) -> i32;
        fn CVPixelBufferGetBaseAddress(buffer: *mut c_void) -> *const u8;
        fn CVPixelBufferGetBytesPerRow(buffer: *mut c_void) -> usize;
        fn CVPixelBufferGetWidth(buffer: *mut c_void) -> usize;
        fn CVPixelBufferGetHeight(buffer: *mut c_void) -> usize;
        fn CVPixelBufferGetPixelFormatType(buffer: *mut c_void) -> u32;
        fn CVPixelBufferGetIOSurface(buffer: *mut c_void) -> *const c_void;
    }

    pub fn middle(frame: &VideoFrame) -> [u8; 4] {
        let buffer = frame.pixel_buffer().unwrap().as_ptr();
        // SAFETY: a live pixel buffer of the frame, locked read-only while it is read.
        unsafe {
            assert_eq!(
                CVPixelBufferGetPixelFormatType(buffer),
                u32::from_be_bytes(*b"BGRA")
            );
            assert!(
                !CVPixelBufferGetIOSurface(buffer).is_null(),
                "not an IOSurface"
            );
            const READ_ONLY: u64 = 1;
            assert_eq!(CVPixelBufferLockBaseAddress(buffer, READ_ONLY), 0);
            let (width, height) = (
                CVPixelBufferGetWidth(buffer),
                CVPixelBufferGetHeight(buffer),
            );
            let at = (height / 2) * CVPixelBufferGetBytesPerRow(buffer) + (width / 2) * 4;
            let pixel = CVPixelBufferGetBaseAddress(buffer).add(at);
            let pixel = [*pixel, *pixel.add(1), *pixel.add(2), *pixel.add(3)];
            CVPixelBufferUnlockBaseAddress(buffer, READ_ONLY);
            pixel
        }
    }
}

#[test]
fn a_seek_goes_to_the_picture_at_that_time() {
    let Some(movie) = movie() else {
        return;
    };
    let mut demuxer = open(&movie, false);
    demuxer.seek(2 * SECOND + SECOND / 2).unwrap();
    let (video, audio) = decode_all(&mut demuxer);
    // From the keyframe at or before 2.5 s: whatever comes first is not after it.
    let first = video.first().unwrap();
    assert!(
        first.pts_nanos <= 2 * SECOND + SECOND / 2,
        "{}",
        first.pts_nanos
    );
    let at = video
        .iter()
        .find(|frame| frame.pts_nanos >= 2 * SECOND + SECOND / 2)
        .unwrap();
    assert!(close(middle(at), BLUE));
    assert!(audio.first().unwrap().pts_nanos <= 2 * SECOND + SECOND / 2 + SECOND / 10);

    // The player drops what is before the time it was sent to.
    let player = Player::open(movie.to_str().unwrap(), options(false)).unwrap();
    player.seek(SECOND + SECOND / 2);
    let frame = wait_for(|| player.video_at(i64::MAX)).expect("a frame after the seek");
    assert!(frame.pts_nanos + frame.duration_nanos > SECOND + SECOND / 2);
    let sound = wait_for(|| player.audio()).expect("sound after the seek");
    assert!(sound.end_nanos() > SECOND + SECOND / 2);
}

#[test]
fn a_trim_copies_the_part_from_the_keyframe_before_its_start_to_its_end() {
    let Some(movie) = movie() else {
        return;
    };
    let out = folder().join("trimmed.mkv");
    let _ = std::fs::remove_file(&out);
    let (input, output) = (movie.to_str().unwrap(), out.to_str().unwrap());
    streamgg_ffmpeg::trim(input, output, SECOND + SECOND / 5, 2 * SECOND - SECOND / 10)
        .expect("the trim is written");

    let mut demuxer = open(&out, false);
    let (video, audio) = decode_all(&mut demuxer);
    let (first, last) = (video.first().unwrap(), video.last().unwrap());
    assert_eq!(first.pts_nanos, 0, "the copy starts at 0");
    // It ends in the green second, and holds no more than from the start of the file to there.
    assert!(close(middle(last), GREEN));
    assert!(last.pts_nanos < 2 * SECOND, "{}", last.pts_nanos);
    assert!(video.len() <= 57, "{} frames", video.len());
    assert!(!audio.is_empty(), "the sound is copied too");

    // A trim that ends before it starts, or of a file that is not there, is an error.
    assert!(streamgg_ffmpeg::trim(input, output, 2 * SECOND, SECOND).is_err());
    let missing = folder().join("missing.mp4");
    assert!(streamgg_ffmpeg::trim(missing.to_str().unwrap(), output, 0, SECOND).is_err());
}

fn options(looping: bool) -> PlayerOptions {
    PlayerOptions {
        hardware: true,
        looping,
    }
}

fn wait_for<T>(mut take: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(value) = take() {
            return Some(value);
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    None
}

#[test]
fn a_looping_player_goes_on_past_the_end_with_growing_timestamps() {
    let Some(movie) = movie() else {
        return;
    };
    let player = Player::open(movie.to_str().unwrap(), options(true)).unwrap();
    // Takes what a clock that runs fast would: 7 s of a 3 s file.
    let (mut last_video, mut tones) = (-1, Vec::new());
    let (mut clock, mut started) = (0, false);
    // Sound that is not due yet: taken from the player, so it waits here.
    let mut early = None;
    let deadline = Instant::now() + Duration::from_secs(20);
    while clock < 7 * SECOND && Instant::now() < deadline {
        if let Some(frame) = player.video_at(clock) {
            assert!(frame.pts_nanos > last_video);
            last_video = frame.pts_nanos;
        }
        while let Some(sound) = early.take().or_else(|| player.audio()) {
            if sound.pts_nanos > clock + SECOND {
                early = Some(sound);
                break;
            }
            if let Some(tone) = tone_starts(std::slice::from_ref(&sound))
                && tones.last().is_none_or(|last| tone - last > SECOND)
            {
                tones.push(tone);
            }
        }
        // The clock starts once the first frames are there.
        started |= player.ready();
        if started {
            clock += SECOND / 100;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(player.failure().is_none());
    assert!(!player.finished());
    assert!(
        last_video > 6 * SECOND,
        "the last picture was at {last_video}"
    );
    // The tone of the green second, once a pass: at 1 s, 4 s and 7 s.
    assert_eq!(tones.len(), 3, "{tones:?}");
    for (pass, tone) in tones.iter().enumerate() {
        let expected = (1 + 3 * pass as i64) * SECOND;
        assert!((tone - expected).abs() < SECOND / 100, "{tones:?}");
    }
}

#[test]
fn a_player_that_does_not_loop_finishes() {
    let path = wav(1);
    let player = Player::open(path.to_str().unwrap(), options(false)).unwrap();
    let mut frames = 0;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        // Finished first: sound decoded before that is all in the queue then.
        let finished = player.finished();
        match player.audio() {
            Some(sound) => frames += sound.samples.len() / 2,
            None if finished => break,
            None => std::thread::sleep(Duration::from_millis(1)),
        }
    }
    assert!(player.finished());
    assert_eq!(player.info().unwrap().video, None);
    assert!(frames.abs_diff(48_000) < 1024, "{frames}");
}

#[test]
fn sound_comes_out_with_the_channels_asked_for() {
    const FIVE_POINT_ONE: u64 = 0x3f;
    // 5.1, each channel at its own level: front left and right, centre, LFE, back left and right.
    let levels = [1000i16, 2000, 3000, 4000, 5000, 6000];
    let surround = write_wav("surround.wav", 48_000, 6, levels.repeat(4800));
    let heard = |file: &Path, mask: Option<u64>| -> Vec<f32> {
        let mut demuxer = open(file, false);
        if let Some(mask) = mask {
            demuxer.set_channel_mask(mask);
        }
        let (_, audio) = decode_all(&mut demuxer);
        let channels = mask.unwrap_or(0x3).count_ones() as usize;
        assert!(audio.iter().all(|frame| frame.channels == channels));
        let frames: usize = audio
            .iter()
            .map(|frame| frame.samples.len() / channels)
            .sum();
        let end = audio.last().unwrap().end_nanos();
        assert!((end - frames as i64 * SECOND / 48_000).abs() < SECOND / 1000);
        // One frame, in the file's units.
        let frame = &audio[0].samples[..channels];
        frame
            .iter()
            .map(|sample| (sample * 32_768.0).round())
            .collect()
    };
    let same = levels.map(f32::from);
    assert_eq!(heard(&surround, Some(FIVE_POINT_ONE)), same);
    // Stereo unless it is asked for; the centre and the back 3 dB down, no LFE.
    let half = 0.5f32.sqrt();
    let left = (1000.0 + (3000.0 + 5000.0) * half).round();
    let right = (2000.0 + (3000.0 + 6000.0) * half).round();
    assert_eq!(heard(&surround, None), [left, right]);
    assert_eq!(heard(&surround, Some(0xb)), [left, right, 4000.0]);

    // Fewer channels than asked for: stereo and mono are the front pair.
    let stereo = write_wav("stereo.wav", 48_000, 2, [1000i16, 2000].repeat(4800));
    let front = [1000.0, 2000.0, 0.0, 0.0, 0.0, 0.0];
    assert_eq!(heard(&stereo, Some(FIVE_POINT_ONE)), front);
    let mono = write_wav("mono.wav", 48_000, 1, vec![1000; 4800]);
    let both = [1000.0, 1000.0, 0.0, 0.0, 0.0, 0.0];
    assert_eq!(heard(&mono, Some(FIVE_POINT_ONE)), both);
}

#[test]
fn a_wav_at_44_1_khz_mono_comes_out_at_48_khz_stereo() {
    let mut demuxer = open(&wav(2), false);
    assert_eq!(demuxer.info().video, None);
    let (_, audio) = decode_all(&mut demuxer);
    let samples: Vec<f32> = audio
        .iter()
        .flat_map(|frame| frame.samples.clone())
        .collect();
    let frames = samples.len() / 2;
    assert!(frames.abs_diff(96_000) < 1024, "{frames} frames");
    let left: Vec<f32> = samples.iter().step_by(2).copied().collect();
    let (frames_of_two, _) = samples.as_chunks::<2>();
    assert!(frames_of_two.iter().all(|[left, right]| left == right));
    // Still 1 kHz: two zero crossings a period.
    let crossings = left
        .windows(2)
        .filter(|pair| (pair[0] < 0.0) != (pair[1] < 0.0))
        .count();
    assert!(crossings.abs_diff(4000) < 10, "{crossings} crossings");
    let peak = left
        .iter()
        .fold(0f32, |peak, sample| peak.max(sample.abs()));
    assert!((peak - 16_000.0 / 32_768.0).abs() < 0.02, "{peak}");
}

#[test]
fn an_animated_gif_decodes_in_software_to_bgra() {
    let Some(gif) = make("gif", "frames.gif", &[]) else {
        return;
    };
    // Asked for the hardware: GIF has none and is decoded in software.
    let mut demuxer = open(&gif, true);
    assert_eq!(demuxer.info().video, Some((64, 64)));
    let (video, _) = decode_all(&mut demuxer);
    let colors: Vec<[u8; 4]> = video.iter().map(middle).collect();
    assert_eq!(colors, [RED, GREEN, BLUE, WHITE]);
    for (index, frame) in video.iter().enumerate() {
        assert_eq!(frame.pts_nanos, index as i64 * SECOND / 10);
    }
}

#[test]
fn a_missing_or_broken_file_is_an_error() {
    let cancel = Arc::new(AtomicBool::new(false));
    let missing = folder().join("missing.mp4");
    let error = Demuxer::open(missing.to_str().unwrap(), true, Arc::clone(&cancel))
        .err()
        .expect("a missing file does not open");
    assert_eq!(error.kind, ErrorKind::BadPath, "{error}");

    let broken = folder().join("broken.mp4");
    std::fs::write(&broken, b"not a movie at all, just some text in a file").unwrap();
    let error = Demuxer::open(broken.to_str().unwrap(), true, cancel)
        .err()
        .expect("a broken file does not open");
    assert_eq!(error.kind, ErrorKind::Other, "{error}");

    // The player says so instead of playing.
    let player = Player::open(broken.to_str().unwrap(), options(false)).unwrap();
    assert!(wait_for(|| player.failure()).is_some());
    assert!(!player.ready());
}

#[test]
fn a_local_file_reaches_only_files_and_a_url_only_the_network() {
    let cancel = || Arc::new(AtomicBool::new(false));
    let tone = wav(1);
    let local = format!("file:{}", tone.to_str().unwrap());
    assert!(Demuxer::open(&local, false, cancel()).unwrap().info().audio);

    // What is not an http(s) URL is opened as a file, so no other protocol is reached.
    let error = Demuxer::open("tcp://127.0.0.1:9", false, cancel())
        .err()
        .expect("a tcp input does not open");
    assert!(error.message.contains("whitelist"), "{error}");

    // An http URL still opens, here from a server on this machine.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let body = std::fs::read(&tone).unwrap();
    std::thread::spawn(move || {
        use std::io::{BufRead, BufReader, Write};
        for mut stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|read| read > 2) {
                line.clear();
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
        }
    });
    let url = format!("http://127.0.0.1:{port}/tone.wav");
    assert!(Demuxer::open(&url, false, cancel()).unwrap().info().audio);
}

#[test]
fn a_looping_player_that_was_sent_to_a_position_plays_every_later_pass_from_its_start() {
    let Some(movie) = movie() else {
        return;
    };
    let player = Player::open(movie.to_str().unwrap(), options(true)).unwrap();
    // Resumed at 2 s of the 3 s file: the first pass is its last second, then two whole ones.
    player.seek(2 * SECOND);
    wait_for(|| player.ready().then_some(())).expect("the first frames after the seek");
    // A clock that runs as fast as the decoder, and takes the sound up to its time. It goes to the
    // middle of the next picture (30 a second) only once the one before was taken: a clock that ran
    // on by itself skips the pictures a decoder slowed by a busy machine did not have ready yet.
    const PICTURE: i64 = SECOND / 30;
    let (mut pictures, mut sounds) = (Vec::new(), Vec::new());
    for index in 0..5 * 30 {
        let clock = 2 * SECOND + index * PICTURE + PICTURE / 2;
        pictures.extend(wait_for(|| player.video_at(clock)).map(|frame| frame.pts_nanos));
        while sounds.last().is_none_or(|last| *last <= clock)
            && let Some(sound) = wait_for(|| player.audio())
        {
            sounds.push(sound.pts_nanos);
        }
    }
    assert!(player.failure().is_none());
    // The second pass starts where the first ended, at 3 s, and the third at 6 s: the first
    // half second of each has its 15 pictures and its sound.
    for pass in [3 * SECOND, 6 * SECOND] {
        let start = pass..pass + SECOND / 2;
        let shown = pictures.iter().filter(|at| start.contains(at)).count();
        assert_eq!(shown, 15, "the pass from {pass}: {pictures:?}");
        let first = pass..pass + SECOND / 20;
        assert!(sounds.iter().any(|at| first.contains(at)), "{sounds:?}");
    }
}

/// An EBML element: its id, its size in eight bytes, its body.
fn element(id: &[u8], body: &[u8]) -> Vec<u8> {
    let size = body.len() as u64 | 1 << 56;
    [id, &size.to_be_bytes(), body].concat()
}

fn number(id: &[u8], value: u64) -> Vec<u8> {
    element(id, &value.to_be_bytes())
}

/// A Matroska track: `kind` 1 is video, 2 audio; `details` is its `Video` or `Audio` element.
fn track(number_: u64, kind: u64, codec: &str, private: &[u8], details: Vec<u8>) -> Vec<u8> {
    let entry = [
        number(&[0xD7], number_),
        number(&[0x73, 0xC5], number_),
        number(&[0x83], kind),
        element(&[0x86], codec.as_bytes()),
        element(&[0x63, 0xA2], private),
        details,
    ];
    element(&[0xAE], &entry.concat())
}

/// The `Audio` element of 48 kHz stereo, 16 bits where the codec asks.
fn stereo() -> Vec<u8> {
    let rate = element(&[0xB5], &48_000f64.to_be_bytes());
    let details = [rate, number(&[0x9F], 2), number(&[0x62, 0x64], 16)];
    element(&[0xE1], &details.concat())
}

/// Writes a Matroska file with the time base the format has by default, a millisecond: each
/// block is a track number, its time in milliseconds and a frame, in the order of the file.
fn matroska(name: &str, tracks: &[Vec<u8>], blocks: &[(u8, u64, &[u8])]) -> PathBuf {
    let header = [
        number(&[0x42, 0x86], 1),
        number(&[0x42, 0xF7], 1),
        number(&[0x42, 0xF2], 4),
        number(&[0x42, 0xF3], 8),
        element(&[0x42, 0x82], b"matroska"),
        number(&[0x42, 0x87], 2),
        number(&[0x42, 0x85], 2),
    ];
    let info = number(&[0x2A, 0xD7, 0xB1], 1_000_000);
    let mut segment = element(&[0x15, 0x49, 0xA9, 0x66], &info);
    segment.extend(element(&[0x16, 0x54, 0xAE, 0x6B], &tracks.concat()));
    for (track, millis, frame) in blocks {
        // A cluster of its own for each block: a keyframe at the cluster's time.
        let block = [&[0x80 | track, 0, 0, 0x80], *frame].concat();
        let cluster = [number(&[0xE7], *millis), element(&[0xA3], &block)].concat();
        segment.extend(element(&[0x1F, 0x43, 0xB6, 0x75], &cluster));
    }
    let mut file = element(&[0x1A, 0x45, 0xDF, 0xA3], &header.concat());
    file.extend(element(&[0x18, 0x53, 0x80, 0x67], &segment));
    let out = folder().join(name);
    std::fs::write(&out, file).unwrap();
    out
}

#[test]
fn sound_whose_container_counts_in_milliseconds_comes_out_without_gaps() {
    // AAC-LC at 48 kHz: a frame is 1024 samples, 21.333 ms, which Matroska writes as 0, 21, 43,
    // 64 ms. The frame is silence.
    const AAC_FRAME: &[u8] = &[0x21, 0x10, 0x04, 0x60, 0x8c, 0x1c];
    let aac = track(1, 2, "A_AAC", &[0x11, 0x90], stereo());
    let times: Vec<u64> = (0..141u64)
        .map(|n| (n * 1024 * 1000 + 24_000) / 48_000)
        .collect();
    assert_eq!(times[..4], [0, 21, 43, 64]);
    let blocks: Vec<_> = times.iter().map(|at| (1, *at, AAC_FRAME)).collect();
    let mut demuxer = open(&matroska("millis.mkv", &[aac], &blocks), false);
    let (_, audio) = decode_all(&mut demuxer);
    assert_eq!(audio.len(), 141);
    // Each frame at a whole number of frame durations, where the one before ended.
    let duration = 1024 * SECOND / 48_000;
    for (index, frame) in audio.iter().enumerate() {
        assert_eq!(frame.samples.len(), 2 * 1024);
        assert_eq!(frame.pts_nanos, index as i64 * duration, "frame {index}");
    }

    // A real gap stays one: the frames after it are where the file says.
    let mut late = blocks.clone();
    for (_, at, _) in &mut late[70..] {
        *at += 500;
    }
    let mut demuxer = open(
        &matroska(
            "gap.mkv",
            &[track(1, 2, "A_AAC", &[0x11, 0x90], stereo())],
            &late,
        ),
        false,
    );
    let (_, audio) = decode_all(&mut demuxer);
    assert_eq!(audio[69].pts_nanos, 69 * duration);
    assert_eq!(
        audio[70].pts_nanos,
        (times[70] as i64 + 500) * SECOND / 1000
    );
    assert_eq!(audio[71].pts_nanos, audio[70].end_nanos());
}

#[test]
fn a_file_whose_video_comes_long_after_its_sound_still_starts() {
    // 40 MB of sound (a megabyte a block: 5.46 s of 16-bit stereo), and only then the
    // pictures of the same time: more than the player keeps of one stream while it waits for
    // the other.
    const PNG: [u8; 76] = [
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x02, 0x08, 0x06, 0x00, 0x00, 0x00, 0x72,
        0xB6, 0x0D, 0x24, 0x00, 0x00, 0x00, 0x13, 0x49, 0x44, 0x41, 0x54, 0x78, 0xDA, 0x63, 0xF8,
        0xCF, 0xC0, 0xF0, 0x1F, 0x0C, 0x81, 0x34, 0x08, 0x34, 0x00, 0x00, 0x49, 0x49, 0x09, 0x78,
        0x9C, 0x51, 0x17, 0x92, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60,
        0x82,
    ];
    // A `BITMAPINFOHEADER`: 2 × 2 pixels, one plane, 32 bits, compression `MPNG`.
    let mut bitmap = Vec::new();
    for value in [
        40u32,
        2,
        2,
        1 | 32 << 16,
        u32::from_le_bytes(*b"MPNG"),
        0,
        0,
        0,
        0,
        0,
    ] {
        bitmap.extend_from_slice(&value.to_le_bytes());
    }
    let size = [number(&[0xB0], 2), number(&[0xBA], 2)].concat();
    let video = track(1, 1, "V_MS/VFW/FOURCC", &bitmap, element(&[0xE0], &size));
    let sound = track(2, 2, "A_PCM/INT/LIT", &[], stereo());
    let silence = vec![0u8; 1 << 20];
    let millis = |block: u64| block * (1 << 20) * 1000 / (48_000 * 4);
    let mut blocks: Vec<(u8, u64, &[u8])> = (0..40).map(|n| (2, millis(n), &silence[..])).collect();
    blocks.extend((0..3).map(|n| (1, n * 100, &PNG[..])));
    let path = matroska("apart.mkv", &[video, sound], &blocks);

    let player = Player::open(path.to_str().unwrap(), options(false)).unwrap();
    let ready = wait_for(|| player.ready().then_some(()));
    assert!(player.failure().is_none(), "{:?}", player.failure());
    assert!(ready.is_some(), "the first picture was never reached");
    assert_eq!(player.info().unwrap().video, Some((2, 2)));
    assert!(player.video_at(0).is_some());
    let _ = std::fs::remove_file(path);
}
