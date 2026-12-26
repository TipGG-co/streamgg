//! Muxes a short made-up stream into each kind of file, and checks how connection failures and
//! the cancel flag come back. A muxer does not look inside the packets (beyond the framing of
//! AV1's OBUs), so a real configuration record with dummy frames is enough.
//!
//! The publish test needs an RTMP server. By default it looks for one on 127.0.0.1:1935 (for
//! example the MediaMTX of `scripts/fetch-mediamtx.sh`) and is skipped with a message when none
//! listens. `STREAMGG_TEST_RTMP=rtmp://host:port/app` (or `rtmps://`, with the server's certificate
//! in `STREAMGG_TEST_RTMP_CA`) names a server, and then a missing server
//! fails the test.

use std::io::Write;
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use streamgg_ffmpeg::{Audio, Error, ErrorKind, Muxer, Stream, Video, VideoCodec, remux};

/// An `AVCDecoderConfigurationRecord`: High profile, level 3.1, one SPS (1280x720) and one PPS.
const AVCC: &[u8] = &[
    1, 0x64, 0x00, 0x1f, 0xff, 0xe1, 0, 26, 0x67, 0x64, 0x00, 0x1f, 0xac, 0xd9, 0x40, 0x50, 0x05,
    0xbb, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00, 0x00, 0x03, 0x03, 0xc0, 0xf1, 0x83, 0x19,
    0x60, 1, 0, 6, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0,
];
const VIDEO: Video<'static> = Video {
    codec: VideoCodec::H264,
    width: 1280,
    height: 720,
    frame_rate: (30, 1),
    config: AVCC,
};
/// An `AudioSpecificConfig`: AAC-LC, 48 kHz, stereo.
const AUDIO: Audio<'static> = Audio {
    sample_rate: 48_000,
    channels: 2,
    config: &[0x11, 0x90],
};
const AAC_FRAME: &[u8] = &[0x21, 0x10, 0x04, 0x60, 0x8c, 0x1c];
const SECOND: i64 = 1_000_000_000;
/// Must never show in an error.
const KEY: &str = "sk_live_do_not_log_1234";
const DEFAULT_SINK: &str = "rtmp://127.0.0.1:1935/live";

/// One access unit with a single NAL unit after its 4-byte length: an IDR slice or another one.
fn access_unit(keyframe: bool) -> Vec<u8> {
    let mut unit = vec![0, 0, 1, 0, if keyframe { 0x65 } else { 0x41 }];
    unit.resize(4 + 256, 0x80);
    unit
}

/// Two seconds of 30 frames a second with a keyframe each second, and the audio next to it, in
/// the order of their timestamps.
fn write_stream(muxer: &mut Muxer) -> Result<(), Error> {
    write_seconds(muxer, 2, false)
}

/// `live`: each packet is written when its time has come, as an encoder would deliver it.
fn write_seconds(muxer: &mut Muxer, seconds: i64, live: bool) -> Result<(), Error> {
    let started = Instant::now();
    let (mut frames, mut audio_frames) = (0, 0);
    loop {
        let video_time = frames * SECOND / 30;
        let audio_time = audio_frames * 1024 * SECOND / 48_000;
        if video_time >= seconds * SECOND && audio_time >= seconds * SECOND {
            return Ok(());
        }
        if live {
            let due = Duration::from_nanos(video_time.min(audio_time) as u64);
            thread::sleep(due.saturating_sub(started.elapsed()));
        }
        if video_time <= audio_time {
            let keyframe = frames % 30 == 0;
            let unit = access_unit(keyframe);
            muxer.write(Stream::Video, video_time, video_time, keyframe, &unit)?;
            frames += 1;
        } else {
            muxer.write(Stream::Audio, audio_time, audio_time, true, AAC_FRAME)?;
            audio_frames += 1;
        }
    }
}

fn never() -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(false))
}

/// A path for a test's file, in a folder of this test run.
fn file(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("streamgg-ffmpeg-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a folder for the test files");
    dir.join(name)
}

fn open_file(path: &std::path::Path, options: &[(&str, &str)]) -> Result<Muxer, Error> {
    let target = path.to_str().expect("a UTF-8 path");
    Muxer::open(target, None, &VIDEO, &[AUDIO], options, never())
}

fn open_url(url: &str, options: &[(&str, &str)], cancel: Arc<AtomicBool>) -> Error {
    let started = Instant::now();
    let error = Muxer::open(url, Some("flv"), &VIDEO, &[AUDIO], options, cancel)
        .err()
        .expect("nothing takes this stream");
    println!(
        "{url}: {:?} after {:?}: {error}",
        error.kind,
        started.elapsed()
    );
    assert!(!error.message.contains(KEY), "the key is in {error}");
    error
}

fn contains(data: &[u8], what: &[u8]) -> bool {
    data.windows(what.len()).any(|window| window == what)
}

/// A local server that takes one connection and says nothing: it holds the connection until
/// the returned sender is dropped, or hangs up at once.
fn silent_server(hold: bool) -> (String, mpsc::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
    let address = listener.local_addr().expect("the port");
    let (done, wait) = mpsc::channel::<()>();
    thread::spawn(move || {
        let connection = listener.accept();
        if hold {
            let _ = wait.recv();
        }
        drop(connection);
    });
    (format!("rtmp://{address}/live/{KEY}"), done)
}

/// Muxes the stream into a file of the format its extension names and returns what was written.
fn mux(name: &str, options: &[(&str, &str)]) -> Vec<u8> {
    let path = file(name);
    let mut muxer = open_file(&path, options).unwrap_or_else(|error| panic!("{name}: {error}"));
    write_stream(&mut muxer).unwrap_or_else(|error| panic!("{name}: {error}"));
    muxer
        .finish()
        .unwrap_or_else(|error| panic!("{name}: {error}"));

    let data = std::fs::read(&path).expect("the file was written");
    // 60 frames of 260 bytes and the audio are in it.
    assert!(data.len() > 60 * 260, "{name} has {} bytes", data.len());
    std::fs::remove_file(&path).expect("the file can be removed");
    data
}

#[test]
fn writes_each_kind_of_file() {
    let fragmented = [("movflags", "frag_keyframe+empty_moov+default_base_moof")];
    let mp4 = mux("fragmented.mp4", &fragmented);
    assert!(&mp4[4..8] == b"ftyp" && contains(&mp4, b"moof"));

    let mov = mux("plain.mov", &[]);
    assert!(&mov[4..12] == b"ftypqt  " && contains(&mov, b"moov"));

    // The 5 says that the file has audio and video.
    assert!(mux("stream.flv", &[]).starts_with(b"FLV\x01\x05"));

    let mkv = mux("recording.mkv", &[]);
    assert!(mkv.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) && contains(&mkv, b"matroska"));
}

/// The files and streams say how many channels their sound has.
#[test]
fn the_header_has_the_channels_of_the_sound() {
    // AAC-LC at 48 kHz: mono, stereo, 4.0, 5.1 and 7.1.
    for (channels, config) in [
        (1u16, [0x11, 0x88]),
        (2, [0x11, 0x90]),
        (4, [0x11, 0xa0]),
        (6, [0x11, 0xb0]),
        (8, [0x11, 0xe0]),
    ] {
        let audio = Audio {
            channels: channels.into(),
            config: &config,
            ..AUDIO
        };
        let written = |name: &str| {
            let path = file(name);
            let target = path.to_str().unwrap();
            let mut muxer = Muxer::open(target, None, &VIDEO, &[audio], &[], never()).unwrap();
            write_stream(&mut muxer).unwrap();
            muxer.finish().unwrap();
            let data = std::fs::read(&path).unwrap();
            std::fs::remove_file(&path).unwrap();
            data
        };
        let mp4 = written(&format!("channels-{channels}.mp4"));
        // An AudioSampleEntry: its name, 6 reserved bytes, an index, 8 reserved bytes, the count.
        let entry = mp4.windows(4).position(|name| name == b"mp4a").unwrap();
        let said = [mp4[entry + 20], mp4[entry + 21]];
        assert_eq!(u16::from_be_bytes(said), channels);
        assert!(contains(&mp4, &config));

        // An FLV has it in the AudioSpecificConfig: an AAC sequence header (af 00) with it.
        let flv = written(&format!("channels-{channels}.flv"));
        assert!(
            contains(&flv, &[0xaf, 0x00, config[0], config[1]]),
            "{channels}"
        );
    }
}

#[test]
fn writes_several_audio_streams_and_refuses_one_it_was_not_given() {
    let path = file("tracks.mp4");
    let target = path.to_str().expect("a UTF-8 path");
    let mut muxer = Muxer::open(target, None, &VIDEO, &[AUDIO, AUDIO], &[], never()).unwrap();
    for block in 0..94 {
        let time = block * 1024 * SECOND / 48_000;
        if block % 3 == 0 {
            let keyframe = block == 0;
            let unit = access_unit(keyframe);
            muxer
                .write(Stream::Video, time, time, keyframe, &unit)
                .unwrap();
        }
        for index in [0, 1] {
            muxer.write_audio(index, time, AAC_FRAME).unwrap();
        }
    }
    muxer.finish().unwrap();
    let data = std::fs::read(&path).expect("the file was written");
    let entries = data.windows(4).filter(|window| window == b"mp4a").count();
    assert_eq!(entries, 2, "an AAC sample entry per audio stream");
    std::fs::remove_file(&path).expect("the file can be removed");

    let mut muxer = open_file(&file("one-track.mp4"), &[]).unwrap();
    let error = muxer.write_audio(1, 0, AAC_FRAME).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Other, "{error}");
    drop(muxer);
    let _ = std::fs::remove_file(file("one-track.mp4"));
    let seven = [AUDIO; 7];
    let target = file("seven.mp4");
    let too_many = Muxer::open(target.to_str().unwrap(), None, &VIDEO, &seven, &[], never());
    assert!(too_many.is_err());
}

/// An `HEVCDecoderConfigurationRecord`: Main profile, level 3.1, one VPS, SPS (1280x720) and PPS.
const HVCC: &[u8] = &[
    1, 0x01, 0x60, 0, 0, 0, 0x90, 0, 0, 0, 0, 0, 93, 0xf0, 0, 0xfc, 0xfd, 0xf8, 0xf8, 0, 0, 0x0f,
    3, 0xa0, 0, 1, 0, 24, 0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00,
    0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x5d, 0x95, 0x98, 0x09, 0xa1, 0, 1, 0, 41,
    0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03,
    0x00, 0x5d, 0xa0, 0x02, 0x80, 0x80, 0x2d, 0x16, 0x59, 0x59, 0xa4, 0x93, 0x2b, 0xc0, 0x5a, 0x70,
    0x80, 0x00, 0x01, 0xf4, 0x80, 0x00, 0x3a, 0x98, 0x04, 0xa2, 0, 1, 0, 7, 0x44, 0x01, 0xc1, 0x72,
    0xb4, 0x62, 0x40,
];
/// An `AV1CodecConfigurationRecord`: Main profile, level 3.0, with its sequence header OBU
/// (960x540).
const AV1C: &[u8] = &[
    0x81, 0x04, 0x0c, 0x00, 0x0a, 0x0b, 0x00, 0x00, 0x00, 0x24, 0xcf, 0x7f, 0x0d, 0xbf, 0xff, 0x30,
    0x08,
];

#[test]
fn hevc_and_av1_get_their_sample_entries_and_the_tags_of_enhanced_rtmp() {
    // An IDR slice and another one behind their lengths; a frame OBU with its size.
    let mut slices = [vec![0, 0, 1, 0, 0x26, 0x01], vec![0, 0, 1, 0, 0x02, 0x01]];
    slices
        .iter_mut()
        .for_each(|unit| unit.resize(4 + 256, 0x80));
    let mut obu = vec![0x32, 0x7e];
    obu.resize(2 + 126, 0x80);
    let streams = [
        (
            VideoCodec::Hevc,
            HVCC,
            &slices[..],
            "hvc1",
            "hvcC",
            "V_MPEGH/ISO/HEVC",
        ),
        (
            VideoCodec::Av1,
            AV1C,
            &[obu.clone(), obu][..],
            "av01",
            "av1C",
            "V_AV1",
        ),
    ];
    for (codec, config, frames, entry, record, matroska) in streams {
        let video = Video {
            codec,
            config,
            ..VIDEO
        };
        for extension in ["mp4", "mov", "flv", "mkv"] {
            // FFmpeg's muxer refuses AV1 in a QuickTime file ("only supported in MP4 and AVIF").
            if (codec, extension) == (VideoCodec::Av1, "mov") {
                continue;
            }
            let name = format!("{entry}.{extension}");
            let path = file(&name);
            let target = path.to_str().expect("a UTF-8 path");
            let mut muxer = Muxer::open(target, None, &video, &[], &[], never())
                .unwrap_or_else(|error| panic!("{name}: {error}"));
            for frame in 0..60 {
                let (time, keyframe) = (frame * SECOND / 30, frame % 30 == 0);
                let data = &frames[usize::from(!keyframe)];
                muxer
                    .write(Stream::Video, time, time, keyframe, data)
                    .unwrap_or_else(|error| panic!("{name}: {error}"));
            }
            muxer
                .finish()
                .unwrap_or_else(|error| panic!("{name}: {error}"));
            let data = std::fs::read(&path).expect("the file was written");
            // A copy (a finished recording, a trimmed clip) names the track as the file does.
            for container in ["mp4", "mov"] {
                if codec != VideoCodec::Hevc || extension == "flv" {
                    continue;
                }
                let copy = file(&format!("copy-of-{extension}.{container}"));
                let output = copy.to_str().expect("a UTF-8 path");
                remux(target, output, &AtomicBool::new(false))
                    .unwrap_or_else(|error| panic!("{name} to {container}: {error}"));
                let copied = std::fs::read(&copy).expect("the copy was written");
                std::fs::remove_file(&copy).expect("the copy can be removed");
                assert!(
                    contains(&copied, b"hvc1") && !contains(&copied, b"hev1"),
                    "{name} to {container}"
                );
            }
            std::fs::remove_file(&path).expect("the file can be removed");
            let has = |what: &str| contains(&data, what.as_bytes());
            let head = &config[..config.len().min(22)];
            match extension {
                // `hvc1`, not the `hev1` the muxer writes by itself: Apple's players want it.
                "mp4" | "mov" => assert!(has(entry) && has(record) && !has("hev1"), "{name}"),
                // The FourCC of an enhanced RTMP video tag, and the record. FFmpeg writes the
                // arrays of an `hvcC` again (as not complete, where it is not `hvc1`): what
                // precedes them is as it was given.
                "flv" => assert!(has(entry) && contains(&data, head), "{name}"),
                _ => assert!(has(matroska) && contains(&data, head), "{name}"),
            }
        }
    }
}

#[test]
fn a_drop_without_finish_closes_without_a_trailer() {
    let path = file("dropped.mov");
    let mut muxer = open_file(&path, &[]).expect("the file opens");
    write_stream(&mut muxer).expect("the packets are written");
    drop(muxer);

    let data = std::fs::read(&path).expect("the file was written");
    assert!(data.len() > 60 * 260, "{} bytes", data.len());
    // A MOV file gets its index, the `moov` box, with the trailer.
    assert!(!contains(&data, b"moov"));
    std::fs::remove_file(&path).expect("the file is closed and can be removed");
}

#[test]
fn a_missing_folder_is_a_bad_path() {
    let path = file("no-such-folder").join("a.mp4");
    let error = open_file(&path, &[])
        .err()
        .expect("the folder is not there");
    assert_eq!(error.kind, ErrorKind::BadPath, "{error}");
    assert_ne!(error.code, 0);
}

#[test]
fn an_unknown_option_is_an_error() {
    let path = file("option.mkv");
    let error = open_file(&path, &[("no_such_option", "1")])
        .err()
        .expect("the option is not known");
    assert_eq!(error.kind, ErrorKind::Other, "{error}");
    assert!(error.message.contains("no_such_option"), "{error}");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn the_cancel_flag_ends_writing_to_a_file() {
    let path = file("cancelled.mkv");
    let cancel = never();
    let target = path.to_str().expect("a UTF-8 path");
    let mut muxer =
        Muxer::open(target, None, &VIDEO, &[AUDIO], &[], cancel.clone()).expect("the file opens");
    cancel.store(true, Ordering::Relaxed);
    let error = write_stream(&mut muxer)
        .and_then(|()| muxer.finish())
        .expect_err("the muxer was cancelled");
    assert_eq!(error.kind, ErrorKind::Cancelled, "{error}");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn nothing_listening_is_refused_or_times_out() {
    // Nothing listens on the discard port: the connection is refused at once. Windows retries
    // a refused connect for longer than FFmpeg waits, so there it times out (-138).
    let error = open_url(&format!("rtmp://127.0.0.1:9/live/{KEY}"), &[], never());
    let expected = match cfg!(windows) {
        true => ErrorKind::TimedOut,
        false => ErrorKind::ConnectionRefused,
    };
    assert_eq!(error.kind, expected, "{error}");
}

#[test]
fn an_unknown_host_is_host_not_found() {
    // `.invalid` never resolves (RFC 6761).
    let url = format!("rtmp://streamgg-test.invalid/live/{KEY}");
    let error = open_url(&url, &[], never());
    assert_eq!(error.kind, ErrorKind::HostNotFound, "{error}");
}

#[test]
fn a_server_that_hangs_up_refused_the_stream() {
    let (url, _done) = silent_server(false);
    let error = open_url(&url, &[], never());
    // Closing a connection with unread data resets it: which of the two arrives is a race.
    assert!(
        matches!(error.kind, ErrorKind::Refused | ErrorKind::Reset),
        "{error}"
    );
}

#[test]
fn a_server_that_does_not_speak_tls_fails_the_handshake() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
    let address = listener.local_addr().expect("the port");
    thread::spawn(move || {
        if let Ok((mut connection, _)) = listener.accept() {
            // An HTTP answer where a TLS server hello belongs.
            let _ = connection.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
        }
    });
    let error = open_url(&format!("rtmps://{address}/live/{KEY}"), &[], never());
    assert_eq!(error.kind, ErrorKind::Tls, "{error}");
}

#[test]
fn a_silent_server_runs_into_the_timeout() {
    let (url, _done) = silent_server(true);
    let started = Instant::now();
    let error = open_url(&url, &[("rw_timeout", "500000")], never());
    assert_eq!(error.kind, ErrorKind::TimedOut, "{error}");
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn the_cancel_flag_ends_an_open_that_waits_for_the_server() {
    let (url, _done) = silent_server(true);
    let cancel = never();
    let setter = cancel.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(300));
        setter.store(true, Ordering::Relaxed);
    });
    let started = Instant::now();
    // No timeout: without the flag this would wait for ever.
    let error = open_url(&url, &[], cancel);
    assert_eq!(error.kind, ErrorKind::Cancelled, "{error}");
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[test]
fn the_cancel_flag_ends_a_connect_to_a_black_hole() {
    // An address that answers nothing on most networks; FFmpeg alone would give up after 5 s.
    let cancel = never();
    let setter = cancel.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(300));
        setter.store(true, Ordering::Relaxed);
    });
    let started = Instant::now();
    let error = open_url(&format!("rtmp://10.255.255.1:1935/live/{KEY}"), &[], cancel);
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    // A network that rejects the address at once gets there before the flag does.
    let rejected = error.kind == ErrorKind::Unreachable && elapsed < Duration::from_millis(300);
    assert!(error.kind == ErrorKind::Cancelled || rejected, "{error}");
}

#[test]
fn the_build_is_lgpl() {
    let version = streamgg_ffmpeg::version().expect("FFmpeg loads");
    let license = streamgg_ffmpeg::license().expect("FFmpeg loads");
    let configuration = streamgg_ffmpeg::configuration().expect("FFmpeg loads");
    println!("FFmpeg {version}, {license}\n{configuration}");
    // "LGPL version 2.1 or later" or "... 3 or later"; a GPL build says "GPL version ...", a
    // non-free one "nonfree and unredistributable".
    assert!(license.starts_with("LGPL version "), "{license}");
    for flag in ["--enable-gpl", "--enable-nonfree", "--enable-libx264"] {
        assert!(!configuration.contains(flag), "{configuration}");
    }
}

/// Whether an RTMP or RTMPS server listens at `url`.
fn listens(url: &str) -> bool {
    let (rest, port) = match url.strip_prefix("rtmps://") {
        Some(rest) => (rest, 443),
        None => (url.trim_start_matches("rtmp://"), 1935),
    };
    let authority = rest.split('/').next();
    let address = authority.map(|authority| {
        if authority.contains(':') {
            authority.to_owned()
        } else {
            format!("{authority}:{port}")
        }
    });
    address
        .and_then(|address| address.to_socket_addrs().ok()?.next())
        .is_some_and(|address| TcpStream::connect_timeout(&address, Duration::from_secs(1)).is_ok())
}

#[test]
fn publishes_to_an_rtmp_server() {
    let named = std::env::var("STREAMGG_TEST_RTMP").ok();
    let sink = named.as_deref().unwrap_or(DEFAULT_SINK);
    if !listens(sink) {
        // Whoever names a server wants this test to run: a skip would hide that it did not.
        assert!(named.is_none(), "no RTMP server at {sink}");
        println!(
            "SKIPPED: no RTMP server at {DEFAULT_SINK}. Start one (for example MediaMTX) or set \
             STREAMGG_TEST_RTMP=rtmp://host:port/app."
        );
        return;
    }
    let url = format!("{sink}/streamgg-ffmpeg-test");
    let mut options = vec![("rw_timeout", "5000000")];
    // A test server's own certificate, for rtmps:// (PEM).
    let authority = std::env::var("STREAMGG_TEST_RTMP_CA").ok();
    options.extend(authority.as_deref().map(|file| ("ca_file", file)));
    // `open` returns when the server has answered the publish request.
    let mut muxer = Muxer::open(&url, Some("flv"), &VIDEO, &[AUDIO], &options, never())
        .expect("the server takes the stream");
    // MediaMTX reads two seconds of a stream before it says that it is being published.
    let started = Instant::now();
    write_seconds(&mut muxer, 3, true).expect("the packets are sent");
    // Sent as they come: RTMP's check for a message from the server never waits for one (it
    // did over rtmps:// on macOS, where the TLS layer ignored non-blocking reads).
    let took = started.elapsed();
    assert!(
        took < Duration::from_millis(4500),
        "three live seconds took {took:?}"
    );
    muxer.finish().expect("the stream ends");
    println!("published three seconds to {url}");
}
