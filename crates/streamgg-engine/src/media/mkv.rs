//! A Matroska writer for what the engine records: one video track (H.264, HEVC or AV1) and, when
//! the outputs have an AAC encoder, an AAC track for each audio track recorded.
//!
//! The file is written front to back and stays readable when the app dies: every finished
//! cluster is complete on disk, and the one being written has the "unknown" size a reader takes
//! to mean "until the next element or the end". A clean [`Writer::finish`] goes back once to
//! fill in the sizes, the duration and an index (cues), which is what makes seeking fast.
//!
//! Element ids and layout are from the Matroska specification (RFC 9559).

use std::io::{self, Seek, SeekFrom, Write};

use crate::VideoCodec;

const EBML: u32 = 0x1A45_DFA3;
const SEGMENT: u32 = 0x1853_8067;
const SEEK_HEAD: u32 = 0x114D_9B74;
const SEEK: u32 = 0x4DBB;
const SEEK_ID: u32 = 0x53AB;
const SEEK_POSITION: u32 = 0x53AC;
const VOID: u32 = 0xEC;
const INFO: u32 = 0x1549_A966;
const TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
const DURATION: u32 = 0x4489;
const MUXING_APP: u32 = 0x4D80;
const WRITING_APP: u32 = 0x5741;
const TRACKS: u32 = 0x1654_AE6B;
const TRACK_ENTRY: u32 = 0xAE;
const TRACK_NUMBER: u32 = 0xD7;
const TRACK_UID: u32 = 0x73C5;
const TRACK_TYPE: u32 = 0x83;
const FLAG_LACING: u32 = 0x9C;
const CODEC_ID: u32 = 0x86;
const CODEC_PRIVATE: u32 = 0x63A2;
const DEFAULT_DURATION: u32 = 0x23_E383;
const VIDEO: u32 = 0xE0;
const PIXEL_WIDTH: u32 = 0xB0;
const PIXEL_HEIGHT: u32 = 0xBA;
const CODEC_DELAY: u32 = 0x56AA;
const AUDIO: u32 = 0xE1;
const SAMPLING_FREQUENCY: u32 = 0xB5;
const CHANNELS: u32 = 0x9F;
const CLUSTER: u32 = 0x1F43_B675;
const TIMESTAMP: u32 = 0xE7;
const SIMPLE_BLOCK: u32 = 0xA3;
const CUES: u32 = 0x1C53_BB6B;
const CUE_POINT: u32 = 0xBB;
const CUE_TIME: u32 = 0xB3;
const CUE_TRACK_POSITIONS: u32 = 0xB7;
const CUE_TRACK: u32 = 0xF7;
const CUE_CLUSTER_POSITION: u32 = 0xF1;

/// Timestamps are in milliseconds, Matroska's default scale.
const NANOS_PER_TICK: i64 = 1_000_000;
/// An eight-byte size field that says "unknown".
const UNKNOWN_SIZE: [u8; 8] = [0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];
/// Room kept at the start of the segment for the seek head [`Writer::finish`] writes.
const SEEK_HEAD_ROOM: usize = 160;
/// A cluster starts at a keyframe, and also after this long without one: a block's timestamp is
/// 16 bits relative to its cluster.
const MAX_CLUSTER_MS: i64 = 30_000;

/// The video track of a recording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VideoTrack {
    pub width: u32,
    pub height: u32,
    /// Frames per second, for the track's default frame duration.
    pub fps: u32,
    pub codec: VideoCodec,
    /// The codec's configuration record (`avcC`, `hvcC` or `av1C`), as `Encoded::Header` has it:
    /// the track's CodecPrivate.
    pub config: Vec<u8>,
}

/// The CodecID of a video track (the Matroska codec specifications).
fn codec_id(codec: VideoCodec) -> &'static [u8] {
    match codec {
        VideoCodec::H264 => b"V_MPEG4/ISO/AVC",
        VideoCodec::Hevc => b"V_MPEGH/ISO/HEVC",
        VideoCodec::Av1 => b"V_AV1",
    }
}

/// The audio track of a recording: AAC-LC, 48 kHz, with the channels its `config` says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AudioTrack {
    /// The `AudioSpecificConfig`.
    pub config: Vec<u8>,
    /// The encoder's priming, in nanoseconds: Matroska's codec delay. A block's timestamp is when
    /// its first decoded sample is played plus this; a player subtracts it again.
    pub delay_nanos: u64,
}

/// An element in memory. Everything but the clusters is small enough to build before writing.
#[derive(Default)]
struct Element(Vec<u8>);

impl Element {
    fn id(&mut self, id: u32) {
        let bytes = id.to_be_bytes();
        let skip = bytes.iter().position(|byte| *byte != 0).unwrap_or(3);
        self.0.extend_from_slice(&bytes[skip..]);
    }

    /// A size in eight bytes: simple, and small next to what it measures.
    fn size(&mut self, size: u64) {
        self.0.extend_from_slice(&sized(size));
    }

    fn bytes(&mut self, id: u32, bytes: &[u8]) {
        self.id(id);
        self.size(bytes.len() as u64);
        self.0.extend_from_slice(bytes);
    }

    fn uint(&mut self, id: u32, value: u64) {
        let bytes = value.to_be_bytes();
        let skip = bytes.iter().position(|byte| *byte != 0).unwrap_or(7);
        self.bytes(id, &bytes[skip..]);
    }

    fn master(&mut self, id: u32, children: Element) {
        self.bytes(id, &children.0);
    }

    fn float(&mut self, id: u32, value: f64) {
        self.bytes(id, &value.to_be_bytes());
    }
}

/// Nanoseconds in Matroska ticks, rounded.
fn ticks(nanos: i64) -> i64 {
    (nanos + NANOS_PER_TICK / 2).div_euclid(NANOS_PER_TICK)
}

/// `size` as an eight-byte EBML size.
fn sized(size: u64) -> [u8; 8] {
    // Eight-byte sizes hold 56 bits; no file gets near.
    let mut bytes = (size & 0x00FF_FFFF_FFFF_FFFF).to_be_bytes();
    bytes[0] = 0x01;
    bytes
}

/// Where the cluster being written began, for its size and for the cues.
struct OpenCluster {
    /// Position of the cluster's size field.
    size_at: u64,
    /// Timestamp of the cluster, in ticks.
    time: i64,
}

pub(crate) struct Writer<W: Write + Seek> {
    out: W,
    /// Position of the segment's size field; its data starts eight bytes on.
    segment_size_at: u64,
    /// Position of the duration's eight float bytes.
    duration_at: u64,
    info_at: u64,
    tracks_at: u64,
    cluster: Option<OpenCluster>,
    /// A cue per cluster that starts with a keyframe: its time and position in the segment.
    cues: Vec<(i64, u64)>,
    /// Where the stream ends, in ticks: the last block's time plus its duration.
    end: i64,
    frame_ticks: i64,
    /// The codec delay of each audio track, in ticks.
    audio_delays: Vec<i64>,
}

impl<W: Write + Seek> Writer<W> {
    /// Writes everything that precedes the first cluster.
    pub(crate) fn new(mut out: W, video: &VideoTrack, audio: &[AudioTrack]) -> io::Result<Self> {
        let mut header = Element::default();
        let mut ebml = Element::default();
        ebml.uint(0x4286, 1); // EBMLVersion
        ebml.uint(0x42F7, 1); // EBMLReadVersion
        ebml.uint(0x42F2, 4); // EBMLMaxIDLength
        ebml.uint(0x42F3, 8); // EBMLMaxSizeLength
        ebml.bytes(0x4282, b"matroska"); // DocType
        ebml.uint(0x4287, 4); // DocTypeVersion
        ebml.uint(0x4285, 2); // DocTypeReadVersion
        header.master(EBML, ebml);
        header.id(SEGMENT);
        let segment_size_at = header.0.len() as u64;
        header.0.extend_from_slice(&UNKNOWN_SIZE);
        let segment_start = header.0.len();
        // The seek head goes here once the cues exist.
        header.bytes(VOID, &[0; SEEK_HEAD_ROOM]);

        let info_at = (header.0.len() - segment_start) as u64;
        let mut info = Element::default();
        info.uint(TIMESTAMP_SCALE, NANOS_PER_TICK as u64);
        info.bytes(MUXING_APP, b"StreamGG");
        info.bytes(WRITING_APP, b"StreamGG");
        info.bytes(DURATION, &0f64.to_be_bytes());
        let duration_from_end = 8;
        header.master(INFO, info);
        let duration_at = (header.0.len() - duration_from_end) as u64;

        let tracks_at = (header.0.len() - segment_start) as u64;
        let fps = u64::from(video.fps.max(1));
        let mut picture = Element::default();
        picture.uint(PIXEL_WIDTH, video.width.into());
        picture.uint(PIXEL_HEIGHT, video.height.into());
        let mut track = Element::default();
        track.uint(TRACK_NUMBER, 1);
        track.uint(TRACK_UID, 1);
        track.uint(TRACK_TYPE, 1);
        track.uint(FLAG_LACING, 0);
        track.bytes(CODEC_ID, codec_id(video.codec));
        track.bytes(CODEC_PRIVATE, &video.config);
        track.uint(DEFAULT_DURATION, 1_000_000_000 / fps);
        track.master(VIDEO, picture);
        let mut tracks = Element::default();
        tracks.master(TRACK_ENTRY, track);
        for (number, audio) in (2..).zip(audio) {
            let mut sound = Element::default();
            sound.float(SAMPLING_FREQUENCY, 48_000.0);
            sound.uint(
                CHANNELS,
                super::bitstream::aac_channels(&audio.config).into(),
            );
            let mut track = Element::default();
            track.uint(TRACK_NUMBER, number);
            track.uint(TRACK_UID, number);
            track.uint(TRACK_TYPE, 2);
            track.uint(FLAG_LACING, 0);
            track.bytes(CODEC_ID, b"A_AAC");
            track.bytes(CODEC_PRIVATE, &audio.config);
            track.uint(CODEC_DELAY, audio.delay_nanos);
            track.master(AUDIO, sound);
            tracks.master(TRACK_ENTRY, track);
        }
        header.master(TRACKS, tracks);

        out.write_all(&header.0)?;
        Ok(Self {
            out,
            segment_size_at,
            duration_at,
            info_at,
            tracks_at,
            cluster: None,
            cues: Vec::new(),
            end: 0,
            frame_ticks: (1000 / fps as i64).max(1),
            audio_delays: audio
                .iter()
                .map(|audio| audio.delay_nanos as i64 / NANOS_PER_TICK)
                .collect(),
        })
    }

    fn segment_start(&self) -> u64 {
        self.segment_size_at + 8
    }

    /// Fills in the size of the cluster being written, now that it is complete.
    fn close_cluster(&mut self) -> io::Result<()> {
        let Some(cluster) = self.cluster.take() else {
            return Ok(());
        };
        let end = self.out.stream_position()?;
        self.out.seek(SeekFrom::Start(cluster.size_at))?;
        self.out.write_all(&sized(end - cluster.size_at - 8))?;
        self.out.seek(SeekFrom::Start(end))?;
        Ok(())
    }

    /// Writes one frame of the video track: `data`, as `Packet::data` has it, shown at
    /// `pts_nanos`. Frames come in the order they are shown (the encoders are asked not to
    /// reorder), and the first is a keyframe.
    pub(crate) fn video(&mut self, pts_nanos: i64, keyframe: bool, data: &[u8]) -> io::Result<()> {
        let time = ticks(pts_nanos);
        self.block(1, time, keyframe, keyframe, data)?;
        self.end = self.end.max(time + self.frame_ticks);
        Ok(())
    }

    /// Writes one AAC frame (1024 samples) of audio track `index` (0 for the first), whose first
    /// sample is played at `pts_nanos`. Blocks of all tracks come in the order of their times.
    pub(crate) fn audio(&mut self, index: usize, pts_nanos: i64, data: &[u8]) -> io::Result<()> {
        let Some(&delay) = self.audio_delays.get(index) else {
            return Ok(());
        };
        let time = ticks(pts_nanos);
        // Blocks within a cluster go by the cluster's time: an audio block never starts one.
        self.block(2 + index as u8, time + delay, false, false, data)?;
        // 1024 samples at 48 kHz.
        self.end = self.end.max(time + 21);
        Ok(())
    }

    /// Writes a simple block of `track` at `time` (ticks), starting a cluster at a video keyframe
    /// (`cue`) or when the open one would be too long.
    fn block(
        &mut self,
        track: u8,
        time: i64,
        cue: bool,
        keyframe: bool,
        data: &[u8],
    ) -> io::Result<()> {
        let fits = |cluster: &OpenCluster| (0..MAX_CLUSTER_MS).contains(&(time - cluster.time));
        if cue || !self.cluster.as_ref().is_some_and(fits) {
            self.close_cluster()?;
            let at = self.out.stream_position()?;
            if cue {
                self.cues.push((time, at - self.segment_start()));
            }
            let mut head = Element::default();
            head.id(CLUSTER);
            head.0.extend_from_slice(&UNKNOWN_SIZE);
            head.uint(TIMESTAMP, time.max(0) as u64);
            self.out.write_all(&head.0)?;
            self.cluster = Some(OpenCluster {
                size_at: at + 4,
                time: time.max(0),
            });
        }
        let cluster_time = self.cluster.as_ref().map_or(0, |cluster| cluster.time);
        // In range: a cluster is closed before a block would be 30 s from its start.
        let relative = (time - cluster_time) as i16;
        let mut head = Element::default();
        head.id(SIMPLE_BLOCK);
        head.size(4 + data.len() as u64);
        head.0.push(0x80 | track);
        head.0.extend_from_slice(&relative.to_be_bytes());
        // Every audio frame is a place to start decoding.
        head.0.push(if keyframe || track >= 2 { 0x80 } else { 0 });
        self.out.write_all(&head.0)?;
        self.out.write_all(data)
    }

    /// Completes the file: the last cluster, the cues, the seek head, the duration and the
    /// segment's size. Returns the writer's output, flushed.
    pub(crate) fn finish(mut self) -> io::Result<W> {
        self.close_cluster()?;
        let cues_at = self.out.stream_position()? - self.segment_start();
        let mut cues = Element::default();
        for (time, position) in &self.cues {
            let mut positions = Element::default();
            positions.uint(CUE_TRACK, 1);
            positions.uint(CUE_CLUSTER_POSITION, *position);
            let mut point = Element::default();
            point.uint(CUE_TIME, (*time).max(0) as u64);
            point.master(CUE_TRACK_POSITIONS, positions);
            cues.master(CUE_POINT, point);
        }
        let mut tail = Element::default();
        tail.master(CUES, cues);
        self.out.write_all(&tail.0)?;
        let end = self.out.stream_position()?;

        let mut seek_head = Element::default();
        for (id, position) in [
            (INFO, self.info_at),
            (TRACKS, self.tracks_at),
            (CUES, cues_at),
        ] {
            let mut seek = Element::default();
            seek.bytes(SEEK_ID, &id.to_be_bytes());
            // Fixed width, so the seek head has one size whatever the positions are.
            seek.bytes(SEEK_POSITION, &position.to_be_bytes());
            seek_head.master(SEEK, seek);
        }
        let mut front = Element::default();
        front.master(SEEK_HEAD, seek_head);
        // The room was a void element with a 1 + 8 byte header; what is left of it stays void.
        let room = 9 + SEEK_HEAD_ROOM;
        let left = room - front.0.len() - 9;
        front.bytes(VOID, &vec![0; left]);
        self.out.seek(SeekFrom::Start(self.segment_start()))?;
        self.out.write_all(&front.0)?;

        self.out.seek(SeekFrom::Start(self.duration_at))?;
        self.out.write_all(&(self.end as f64).to_be_bytes())?;
        self.out.seek(SeekFrom::Start(self.segment_size_at))?;
        self.out.write_all(&sized(end - self.segment_start()))?;
        self.out.seek(SeekFrom::Start(end))?;
        self.out.flush()?;
        Ok(self.out)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::Cursor;

    use super::*;

    /// One element of a parsed file.
    #[derive(Debug)]
    pub(crate) struct Parsed<'a> {
        pub id: u32,
        /// `None` for the unknown size.
        pub size: Option<u64>,
        pub data: &'a [u8],
        /// Where the element's id is in the bytes it was parsed from.
        pub at: usize,
    }

    /// Reads the elements in `bytes`, one level. An element of unknown size takes the rest.
    pub(crate) fn elements(bytes: &[u8]) -> Vec<Parsed<'_>> {
        let mut found = Vec::new();
        let mut at = 0;
        while at < bytes.len() {
            let id_length = bytes[at].leading_zeros() as usize + 1;
            let id = bytes[at..at + id_length]
                .iter()
                .fold(0u32, |id, byte| id << 8 | u32::from(*byte));
            let size_at = at + id_length;
            let size_length = bytes[size_at].leading_zeros() as usize + 1;
            let mut size = u64::from(bytes[size_at]) & (0xFF >> size_length);
            for byte in &bytes[size_at + 1..size_at + size_length] {
                size = size << 8 | u64::from(*byte);
            }
            let unknown = size == (1 << (7 * size_length)) - 1;
            let start = size_at + size_length;
            let end = if unknown {
                bytes.len()
            } else {
                start + size as usize
            };
            found.push(Parsed {
                id,
                size: (!unknown).then_some(size),
                data: &bytes[start..end],
                at,
            });
            at = end;
        }
        found
    }

    pub(crate) fn uint(data: &[u8]) -> u64 {
        data.iter()
            .fold(0, |value, byte| value << 8 | u64::from(*byte))
    }

    fn track() -> VideoTrack {
        VideoTrack {
            width: 1920,
            height: 1080,
            fps: 60,
            codec: VideoCodec::H264,
            config: vec![1, 100, 0, 42, 0xFF],
        }
    }

    fn frame(index: i64) -> i64 {
        index * 1_000_000_000 / 60
    }

    fn child<'a>(parent: &'a [u8], id: u32) -> Parsed<'a> {
        let mut children = elements(parent);
        let index = children.iter().position(|element| element.id == id);
        children.swap_remove(index.unwrap_or_else(|| panic!("no element {id:#X}")))
    }

    #[test]
    fn the_track_names_its_codec_and_carries_the_codecs_record() {
        let codecs = [
            (
                VideoCodec::H264,
                &b"V_MPEG4/ISO/AVC"[..],
                vec![1, 100, 0, 42],
            ),
            (
                VideoCodec::Hevc,
                b"V_MPEGH/ISO/HEVC",
                vec![1, 1, 0x60, 0, 0],
            ),
            (VideoCodec::Av1, b"V_AV1", vec![0x81, 0x04, 0x0C, 0]),
        ];
        for (codec, id, config) in codecs {
            let track = VideoTrack {
                codec,
                config: config.clone(),
                ..track()
            };
            let mut writer = Writer::new(Cursor::new(Vec::new()), &track, &[]).unwrap();
            writer.video(0, true, &[1, 2, 3]).unwrap();
            let file = writer.finish().unwrap().into_inner();
            let segment = elements(&file).swap_remove(1).data;
            let entry = child(child(segment, TRACKS).data, TRACK_ENTRY);
            assert_eq!(child(entry.data, CODEC_ID).data, id);
            assert_eq!(child(entry.data, CODEC_PRIVATE).data, config);
        }
    }

    #[test]
    fn a_finished_file_has_sizes_a_duration_and_cues_that_point_at_clusters() {
        let mut writer = Writer::new(Cursor::new(Vec::new()), &track(), &[]).unwrap();
        // Two groups of pictures of three frames each.
        for index in 0..6 {
            let data = [index as u8; 5];
            writer.video(frame(index), index % 3 == 0, &data).unwrap();
        }
        let file = writer.finish().unwrap().into_inner();

        let top = elements(&file);
        assert_eq!(top.len(), 2);
        assert_eq!(top[0].id, EBML);
        assert_eq!(top[1].id, SEGMENT);
        assert_eq!(top[1].size, Some(top[1].data.len() as u64));
        let segment = top[1].data;
        let ids: Vec<_> = elements(segment).iter().map(|element| element.id).collect();
        assert_eq!(ids, [SEEK_HEAD, VOID, INFO, TRACKS, CLUSTER, CLUSTER, CUES]);

        let info = child(segment, INFO);
        let duration = f64::from_be_bytes(child(info.data, DURATION).data.try_into().unwrap());
        // Six frames at 60 a second: the last starts at 83 ms and lasts 16.
        assert_eq!(duration, 99.0);

        let entry = child(child(segment, TRACKS).data, TRACK_ENTRY);
        assert_eq!(child(entry.data, CODEC_ID).data, b"V_MPEG4/ISO/AVC");
        assert_eq!(child(entry.data, CODEC_PRIVATE).data, [1, 100, 0, 42, 0xFF]);
        let picture = child(entry.data, VIDEO);
        assert_eq!(uint(child(picture.data, PIXEL_WIDTH).data), 1920);
        assert_eq!(uint(child(picture.data, PIXEL_HEIGHT).data), 1080);

        let clusters: Vec<_> = elements(segment)
            .into_iter()
            .filter(|element| element.id == CLUSTER)
            .collect();
        let mut times = Vec::new();
        for cluster in &clusters {
            assert!(cluster.size.is_some(), "a finished cluster knows its size");
            let start = uint(child(cluster.data, TIMESTAMP).data) as i64;
            for block in elements(cluster.data) {
                if block.id != SIMPLE_BLOCK {
                    continue;
                }
                assert_eq!(block.data[0], 0x81);
                let relative = i16::from_be_bytes([block.data[1], block.data[2]]);
                times.push((start + i64::from(relative), block.data[3] == 0x80));
                assert_eq!(block.data[4..].len(), 5);
            }
        }
        assert_eq!(
            times,
            [
                (0, true),
                (17, false),
                (33, false),
                (50, true),
                (67, false),
                (83, false)
            ]
        );

        // Every cue names the time of a cluster and the place it starts in the segment.
        let cues = child(segment, CUES);
        let points = elements(cues.data);
        assert_eq!(points.len(), 2);
        for (point, cluster) in points.iter().zip(&clusters) {
            let time = uint(child(point.data, CUE_TIME).data);
            let position = child(point.data, CUE_TRACK_POSITIONS);
            let position = uint(child(position.data, CUE_CLUSTER_POSITION).data);
            assert_eq!(position as usize, cluster.at);
            assert_eq!(time, uint(child(cluster.data, TIMESTAMP).data));
        }

        // The seek head finds the info, the tracks and the cues.
        let seeks = elements(child(segment, SEEK_HEAD).data);
        let targets = [INFO, TRACKS, CUES].map(|id| child(segment, id).at as u64);
        for (seek, target) in seeks.iter().zip(targets) {
            assert_eq!(uint(child(seek.data, SEEK_POSITION).data), target);
        }
    }

    #[test]
    fn a_file_cut_off_while_recording_still_parses_up_to_its_last_frame() {
        let mut writer = Writer::new(Cursor::new(Vec::new()), &track(), &[]).unwrap();
        for index in 0..4 {
            writer.video(frame(index), index % 3 == 0, &[7; 9]).unwrap();
        }
        // No `finish`: what is on disk when the app dies.
        let file = writer.out.into_inner();
        let top = elements(&file);
        assert_eq!(top[1].size, None, "the segment runs to the end of the file");
        let clusters: Vec<_> = elements(top[1].data)
            .into_iter()
            .filter(|element| element.id == CLUSTER)
            .collect();
        // The first cluster was completed; the open one swallows the rest and reads the same.
        assert_eq!(clusters.len(), 2);
        assert!(clusters[0].size.is_some());
        assert_eq!(clusters[1].size, None);
        let blocks = |cluster: &Parsed<'_>| {
            let blocks = elements(cluster.data);
            blocks
                .iter()
                .filter(|element| element.id == SIMPLE_BLOCK)
                .count()
        };
        assert_eq!((blocks(&clusters[0]), blocks(&clusters[1])), (3, 1));
    }

    #[test]
    fn a_long_stretch_without_a_keyframe_still_starts_a_new_cluster() {
        let mut writer = Writer::new(Cursor::new(Vec::new()), &track(), &[]).unwrap();
        writer.video(0, true, &[1]).unwrap();
        writer.video(29_999_000_000, false, &[1]).unwrap();
        writer.video(30_000_000_000, false, &[1]).unwrap();
        let file = writer.finish().unwrap().into_inner();
        let segment = elements(&file).swap_remove(1).data;
        let clusters = elements(segment)
            .into_iter()
            .filter(|element| element.id == CLUSTER)
            .count();
        assert_eq!(clusters, 2);
        // Only the cluster that starts with a keyframe is a place to seek to.
        assert_eq!(elements(child(segment, CUES).data).len(), 1);
    }

    #[test]
    fn audio_tracks_have_their_codec_delay_and_their_blocks_share_the_clusters() {
        let audio = AudioTrack {
            config: vec![0x11, 0x90],
            delay_nanos: 44_000_000,
        };
        let second = AudioTrack {
            delay_nanos: 21_000_000,
            ..audio.clone()
        };
        let tracks = [audio, second];
        let mut writer = Writer::new(Cursor::new(Vec::new()), &track(), &tracks).unwrap();
        writer.video(frame(0), true, &[1]).unwrap();
        writer.audio(0, 0, &[2, 2]).unwrap();
        writer.audio(1, 0, &[6, 6]).unwrap();
        // A track the file does not have is left out.
        writer.audio(2, 0, &[7, 7]).unwrap();
        writer.audio(0, 21_333_333, &[3, 3]).unwrap();
        writer.video(frame(3), true, &[4]).unwrap();
        writer.audio(0, 64_000_000, &[5, 5]).unwrap();
        let file = writer.finish().unwrap().into_inner();
        let segment = elements(&file).swap_remove(1).data;

        let entries = elements(child(segment, TRACKS).data);
        assert_eq!(entries.len(), 3);
        let other = entries[2].data;
        assert_eq!(uint(child(other, TRACK_NUMBER).data), 3);
        assert_eq!(uint(child(other, CODEC_DELAY).data), 21_000_000);
        let sound = entries[1].data;
        assert_eq!(uint(child(sound, TRACK_NUMBER).data), 2);
        assert_eq!(uint(child(sound, TRACK_TYPE).data), 2);
        assert_eq!(child(sound, CODEC_ID).data, b"A_AAC");
        assert_eq!(child(sound, CODEC_PRIVATE).data, [0x11, 0x90]);
        assert_eq!(uint(child(sound, CODEC_DELAY).data), 44_000_000);
        let rate = child(child(sound, AUDIO).data, SAMPLING_FREQUENCY).data;
        assert_eq!(f64::from_be_bytes(rate.try_into().unwrap()), 48_000.0);

        // (track, time) of every block: audio is written 44 ms (the codec delay) later than it
        // plays, and only video keyframes start clusters.
        let mut blocks = Vec::new();
        let clusters = elements(segment).into_iter().filter(|e| e.id == CLUSTER);
        let clusters: Vec<_> = clusters.collect();
        assert_eq!(clusters.len(), 2);
        for cluster in &clusters {
            let start = uint(child(cluster.data, TIMESTAMP).data) as i64;
            for block in elements(cluster.data)
                .iter()
                .filter(|e| e.id == SIMPLE_BLOCK)
            {
                let relative = i16::from_be_bytes([block.data[1], block.data[2]]);
                blocks.push((block.data[0], start + i64::from(relative), block.data[3]));
            }
        }
        assert_eq!(
            blocks,
            [
                (0x81, 0, 0x80),
                (0x82, 44, 0x80),
                (0x83, 21, 0x80),
                (0x82, 65, 0x80),
                (0x81, 50, 0x80),
                (0x82, 108, 0x80)
            ]
        );
        // The cues point at video only.
        assert_eq!(elements(child(segment, CUES).data).len(), 2);
    }
}
