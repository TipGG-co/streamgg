//! Screenshots of the programme: the canvases the render thread read back once ([`Shot`]),
//! written as PNG files on a thread of their own, so that neither the render thread nor the UI
//! waits for the encoding or the disk.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use super::render::Shot;
use crate::Error;

/// How long the writer waits for the render thread's pixels: a frame or two, or a stall.
const PATIENCE: Duration = Duration::from_secs(5);

/// Writes what `shots` brings into `folder` as `stem.png` (and `stem vertical.png`), on a thread
/// of its own. The receiver gets the files, the programme first, or why there are none.
pub(crate) fn write(
    shots: Receiver<Vec<Shot>>,
    folder: PathBuf,
    stem: String,
) -> Result<Receiver<Result<Vec<PathBuf>, Error>>, Error> {
    let (reply, written) = mpsc::channel();
    let thread = std::thread::Builder::new().name("screenshot".into());
    thread
        .spawn(move || {
            let shots = shots.recv_timeout(PATIENCE).unwrap_or_default();
            let _ = reply.send(save(shots, &folder, &stem));
        })
        .map_err(|error| Error::Media(format!("the screenshot thread: {error}")))?;
    Ok(written)
}

fn save(shots: Vec<Shot>, folder: &Path, stem: &str) -> Result<Vec<PathBuf>, Error> {
    if shots.is_empty() {
        return Err(Error::Media("nothing draws the programme".into()));
    }
    let io = |path: &Path| {
        let path = path.to_owned();
        move |source| Error::Io { path, source }
    };
    std::fs::create_dir_all(folder).map_err(io(folder))?;
    let mut written = Vec::new();
    for shot in shots {
        let stem = match shot.vertical {
            true => format!("{stem} vertical"),
            false => stem.to_owned(),
        };
        let png = png(shot.size.width, shot.size.height, &shot.bgra);
        written.push(new_file(folder, &stem, &png).map_err(io(folder))?);
    }
    Ok(written)
}

/// Writes `bytes` to a new file `stem.png` in `folder`, or `stem (2).png` and so on when that
/// is taken.
fn new_file(folder: &Path, stem: &str, bytes: &[u8]) -> io::Result<PathBuf> {
    for number in 1.. {
        let path = match number {
            1 => folder.join(format!("{stem}.png")),
            number => folder.join(format!("{stem} ({number}).png")),
        };
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => return file.write_all(bytes).map(|()| path),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    unreachable!("some number is free")
}

/// An RGB PNG of `width` × `height` pixels from `bgra` (blue, green, red, alpha, row by row from
/// the top; the canvas is opaque, so alpha is left out).
// shortcut: the image data is stored, not compressed (a 1080p screenshot is about 6 MB, a
// compressed one 1 to 3); compress it with the OS's encoder (ImageIO, WIC) if the size matters.
pub(crate) fn png(width: u32, height: u32, bgra: &[u8]) -> Vec<u8> {
    let mut raw = Vec::with_capacity((width as usize * 3 + 1) * height as usize);
    for row in bgra.chunks_exact(width as usize * 4).take(height as usize) {
        // Filter type 0: the row as it is.
        raw.push(0);
        for [blue, green, red, _] in row.as_chunks::<4>().0 {
            raw.extend_from_slice(&[*red, *green, *blue]);
        }
    }
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut header = Vec::with_capacity(13);
    header.extend_from_slice(&width.to_be_bytes());
    header.extend_from_slice(&height.to_be_bytes());
    // 8 bits a channel, colour type 2 (RGB), deflate, filtering method 0, not interlaced.
    header.extend_from_slice(&[8, 2, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &header);
    chunk(&mut out, b"IDAT", &zlib_stored(&raw));
    chunk(&mut out, b"IEND", &[]);
    out
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

/// A zlib stream of `data` in stored (uncompressed) deflate blocks.
fn zlib_stored(data: &[u8]) -> Vec<u8> {
    const BLOCK: usize = 65_535;
    let mut out = Vec::with_capacity(data.len() + data.len() / BLOCK * 5 + 11);
    // Deflate with a 32 KiB window, no dictionary; the check bits make the pair a multiple of 31.
    out.extend_from_slice(&[0x78, 0x01]);
    let mut blocks = data.chunks(BLOCK).peekable();
    if blocks.peek().is_none() {
        out.extend_from_slice(&[1, 0, 0, 0xFF, 0xFF]);
    }
    while let Some(block) = blocks.next() {
        out.push(u8::from(blocks.peek().is_none()));
        let length = block.len() as u16;
        out.extend_from_slice(&length.to_le_bytes());
        out.extend_from_slice(&(!length).to_le_bytes());
        out.extend_from_slice(block);
    }
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0_u32;
    for byte in data {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1_u32, 0_u32);
    // 5552 bytes is the most that cannot overflow before the modulo.
    for block in data.chunks(5552) {
        for byte in block {
            a += u32::from(*byte);
            b += a;
        }
        (a, b) = (a % 65_521, b % 65_521);
    }
    b << 16 | a
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CanvasSize;

    #[test]
    fn the_checksums_are_the_ones_png_and_zlib_use() {
        assert_eq!(crc32(b"IEND"), 0xAE42_6082);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(adler32(b"Wikipedia"), 0x11E6_0398);
    }

    #[test]
    fn a_png_has_its_size_and_its_rows_as_red_green_blue() {
        // Two pixels, blue-green-red-alpha: red, then blue.
        let png = png(2, 1, &[0, 0, 255, 255, 255, 0, 0, 255]);
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&png[12..16], b"IHDR");
        assert_eq!(&png[16..24], &[0, 0, 0, 2, 0, 0, 0, 1]);
        assert_eq!(&png[png.len() - 12..], b"\0\0\0\0IEND\xAE\x42\x60\x82");
        // The one stored block holds the filter byte and the two pixels.
        let raw = [0, 255, 0, 0, 0, 0, 255];
        let at = png.windows(raw.len()).position(|window| window == raw);
        assert!(at.is_some(), "{png:?}");
    }

    #[test]
    fn a_large_picture_takes_several_stored_blocks() {
        let data = vec![7_u8; 70_000];
        let stream = zlib_stored(&data);
        // Header, two blocks of five bytes before their data, and the checksum.
        assert_eq!(stream.len(), 2 + 5 + 65_535 + 5 + 4_465 + 4);
        assert_eq!(stream[2], 0, "the first block is not the last");
        assert_eq!(stream[2 + 5 + 65_535], 1, "the second is");
    }

    #[test]
    fn screenshots_are_written_with_their_names_and_never_over_another() {
        let folder = std::env::temp_dir().join(format!("streamgg-shots-{}", std::process::id()));
        let shot = |vertical| Shot {
            size: CanvasSize {
                width: 1,
                height: 1,
            },
            bgra: vec![0, 0, 0, 255],
            vertical,
        };
        let first = save(vec![shot(false), shot(true)], &folder, "Screenshot").unwrap();
        let names = |paths: &[PathBuf]| -> Vec<String> {
            let name = |path: &PathBuf| path.file_name().unwrap().to_string_lossy().into_owned();
            paths.iter().map(name).collect()
        };
        assert_eq!(names(&first), ["Screenshot.png", "Screenshot vertical.png"]);
        let second = save(vec![shot(false)], &folder, "Screenshot").unwrap();
        assert_eq!(names(&second), ["Screenshot (2).png"]);
        assert!(save(Vec::new(), &folder, "Screenshot").is_err());
        let _ = std::fs::remove_dir_all(folder);
    }
}
