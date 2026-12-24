//! The video bitrate YouTube Studio expects at each output height and frame rate, in kbps: below
//! it, it warns that the stream's bitrate is lower than recommended. 6800 at 1080p60 is what it
//! named on a live stream; the others are the middle of the ranges in YouTube's older table of
//! live encoder settings, where 1080p60's (4500-9000) has that same middle.
//! shortcut: YouTube does not publish the warning's figures; replace a row once its warning names
//! another.

use crate::services::settings::StreamService;

/// `(height, high frame rate, kbps)`, tallest first.
const YOUTUBE: [(u32, bool, u32); 8] = [
    (2160, true, 35_500),
    (2160, false, 23_500),
    (1440, true, 13_500),
    (1440, false, 9500),
    (1080, true, 6800),
    (1080, false, 4500),
    (720, true, 4100),
    (720, false, 2750),
];

/// The least bitrate YouTube recommends for a stream of `height` lines at `fps` when `services`
/// has a YouTube destination; `None` otherwise, or below 720p. The other platforms do not warn
/// about a bitrate that is too low.
pub fn youtube_minimum(services: &[StreamService], height: u32, fps: u8) -> Option<u32> {
    if !services.contains(&StreamService::Youtube) {
        return None;
    }
    YOUTUBE
        .iter()
        .find(|(each, high, _)| height >= *each && (fps > 30) == *high)
        .map(|(_, _, kbps)| *kbps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_the_minimum_by_output_height_and_frame_rate_and_nothing_without_youtube() {
        let youtube = [StreamService::Youtube];
        assert_eq!(youtube_minimum(&youtube, 1080, 60), Some(6800));
        assert_eq!(youtube_minimum(&youtube, 1080, 30), Some(4500));
        assert_eq!(youtube_minimum(&youtube, 936, 60), Some(4100));
        assert_eq!(youtube_minimum(&youtube, 720, 48), Some(4100));
        assert_eq!(youtube_minimum(&youtube, 480, 60), None);
        assert_eq!(youtube_minimum(&[StreamService::Twitch], 1080, 60), None);
    }
}
