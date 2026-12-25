//! Hysteretic switcher between lossless dirty-tile mode and hardware H.264/HEVC mode.

use crandesk_proto::message::CodecMode;

/// Output decision for the current captured frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamChoice {
    Tiles,
    VideoH264,
    VideoHevc,
}

/// Switches to hardware video only when a large fraction of the screen changes for several
/// consecutive frames, and returns cleanly to pixel-exact tiles once the screen settles.
pub struct AdaptiveController {
    active: StreamChoice,
    heavy_streak: u32,
    calm_streak: u32,
}

impl Default for AdaptiveController {
    fn default() -> Self {
        Self::new()
    }
}

impl AdaptiveController {
    pub fn new() -> Self {
        Self {
            active: StreamChoice::Tiles,
            heavy_streak: 0,
            calm_streak: 0,
        }
    }

    pub fn choose(
        &mut self,
        mode: CodecMode,
        dirty_fraction: f32,
        has_h264: bool,
        has_hevc: bool,
    ) -> StreamChoice {
        let video_choice = if has_hevc && matches!(mode, CodecMode::Hevc | CodecMode::Auto) {
            Some(StreamChoice::VideoHevc)
        } else if has_h264 {
            Some(StreamChoice::VideoH264)
        } else if has_hevc {
            Some(StreamChoice::VideoHevc)
        } else {
            None
        };

        let next = match mode {
            CodecMode::Tiles => StreamChoice::Tiles,
            CodecMode::H264 if has_h264 => StreamChoice::VideoH264,
            CodecMode::Hevc if has_hevc => StreamChoice::VideoHevc,
            CodecMode::Auto => match video_choice {
                None => StreamChoice::Tiles,
                Some(vc) => {
                    if dirty_fraction >= 0.40 {
                        self.heavy_streak = self.heavy_streak.saturating_add(1);
                        self.calm_streak = 0;
                    } else if dirty_fraction <= 0.12 {
                        self.calm_streak = self.calm_streak.saturating_add(1);
                        self.heavy_streak = 0;
                    } else {
                        self.heavy_streak = 0;
                        self.calm_streak = 0;
                    }
                    if self.active == StreamChoice::Tiles && self.heavy_streak >= 3 {
                        vc
                    } else if self.active != StreamChoice::Tiles && self.calm_streak >= 10 {
                        StreamChoice::Tiles
                    } else {
                        self.active
                    }
                }
            },
            _ => StreamChoice::Tiles,
        };
        self.active = next;
        next
    }
}
