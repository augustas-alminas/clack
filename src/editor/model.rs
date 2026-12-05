//! What the editor shows and what it can be asked to do, independent of drawing (the same
//! split as the settings window): playback position and state, trim range, cursor on/off and
//! the export choices. Times are microseconds from the start of the recording; `now` is any
//! monotonic clock in microseconds, passed in so playback is testable.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Format {
    Gif,
    Mp4,
}

impl Format {
    pub fn id(self) -> &'static str {
        match self {
            Format::Gif => "gif",
            Format::Mp4 => "mp4",
        }
    }
}

/// Output size. `Auto`: GIF at the 96-DPI size (a 200% recording is halved), MP4 at the
/// recorded size (scaled down only where the encoder requires it).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Size {
    Auto,
    Full,
    ThreeQuarters,
    Half,
}

impl Size {
    pub fn id(self) -> &'static str {
        match self {
            Size::Auto => "auto",
            Size::Full => "100",
            Size::ThreeQuarters => "75",
            Size::Half => "50",
        }
    }
}

pub const SIZES: [Size; 4] = [Size::Auto, Size::Full, Size::ThreeQuarters, Size::Half];
pub const GIF_FPS: [u32; 5] = [10, 15, 20, 25, 30];
pub const MP4_FPS: [u32; 3] = [24, 30, 60];
/// Shortest trim range.
pub const MIN_TRIM_US: u64 = 100_000;
/// Widest MP4 the hardware H.264 encoders are expected to take.
pub const MP4_MAX_W: u32 = 4096;

#[derive(Clone, Debug)]
pub struct Model {
    /// Timestamps of the recording's frames, ascending.
    times: Vec<u64>,
    pub duration: u64,
    pub playhead: u64,
    pub trim: (u64, u64),
    /// While playing: (`now` when playback (re)started, position it started from).
    playing: Option<(u64, u64)>,
    pub cursor: bool,
    /// Click highlights.
    pub clicks: bool,
    pub format: Format,
    pub gif_fps: u32,
    pub mp4_fps: u32,
    pub size: Size,
    /// Recorded size in pixels and the DPI scale of its monitor.
    pub w: u32,
    pub h: u32,
    pub scale: f32,
}

impl Model {
    pub fn new(times: Vec<u64>, duration: u64, w: u32, h: u32, scale: f32) -> Model {
        let duration = duration.max(times.last().copied().unwrap_or(0));
        Model {
            times,
            duration,
            playhead: 0,
            trim: (0, duration),
            playing: None,
            cursor: true,
            clicks: true,
            format: Format::Gif,
            gif_fps: 20,
            mp4_fps: 30,
            size: Size::Auto,
            w,
            h,
            scale: scale.max(0.5),
        }
    }

    /// Takes the export choices last used (unknown values keep the defaults).
    pub fn load_prefs(&mut self, ui: &crate::config::UiState) {
        self.format = if ui.export_format == "mp4" { Format::Mp4 } else { Format::Gif };
        if GIF_FPS.contains(&ui.gif_fps) {
            self.gif_fps = ui.gif_fps;
        }
        if MP4_FPS.contains(&ui.mp4_fps) {
            self.mp4_fps = ui.mp4_fps;
        }
        if let Some(z) = SIZES.iter().find(|z| z.id() == ui.export_size) {
            self.size = *z;
        }
    }

    pub fn store_prefs(&self, ui: &mut crate::config::UiState) {
        ui.export_format = self.format.id().into();
        ui.gif_fps = self.gif_fps;
        ui.mp4_fps = self.mp4_fps;
        ui.export_size = self.size.id().into();
    }

    pub fn is_playing(&self) -> bool {
        self.playing.is_some()
    }

    /// Index of the frame shown at the playhead.
    pub fn frame_index(&self) -> usize {
        self.times.partition_point(|t| *t <= self.playhead).saturating_sub(1)
    }

    #[cfg(feature = "devtools")]
    pub fn frames(&self) -> usize {
        self.times.len()
    }

    pub fn play(&mut self, now: u64) {
        if self.playhead < self.trim.0 || self.playhead + 1_000 >= self.trim.1 {
            self.playhead = self.trim.0;
        }
        self.playing = Some((now, self.playhead));
    }

    pub fn pause(&mut self, now: u64) {
        self.update(now);
        self.playing = None;
    }

    pub fn toggle_play(&mut self, now: u64) {
        if self.is_playing() {
            self.pause(now);
        } else {
            self.play(now);
        }
    }

    /// Advances playback to `now`, looping within the trim range. Returns whether it plays.
    pub fn update(&mut self, now: u64) -> bool {
        let Some((t0, from)) = self.playing else { return false };
        let span = (self.trim.1 - self.trim.0).max(1);
        let rel = from.saturating_sub(self.trim.0) + now.saturating_sub(t0);
        self.playhead = self.trim.0 + rel % span;
        true
    }

    /// Moves the playhead (playback continues from there, inside the trim range).
    pub fn seek(&mut self, t: u64, now: u64) {
        self.playhead = t.min(self.duration);
        if self.playing.is_some() {
            self.playhead = self.playhead.clamp(self.trim.0, self.trim.1.saturating_sub(1));
            self.playing = Some((now, self.playhead));
        }
    }

    /// One frame forward (`dir` > 0) or back; pauses.
    pub fn step(&mut self, dir: i32, now: u64) {
        self.pause(now);
        if self.times.is_empty() {
            return;
        }
        let i = self.frame_index();
        let j = if dir > 0 {
            (i + 1).min(self.times.len() - 1)
        } else if self.playhead > self.times[i] {
            i // mid-frame: back to its start first
        } else {
            i.saturating_sub(1)
        };
        self.playhead = self.times[j].min(self.duration);
    }

    /// Moves the trim start; the playhead follows when it falls outside.
    pub fn set_trim_in(&mut self, t: u64, now: u64) {
        let max = self.trim.1.saturating_sub(MIN_TRIM_US.min(self.duration));
        self.trim.0 = t.min(max);
        if self.playhead < self.trim.0 {
            self.playhead = self.trim.0;
        }
        self.restart(now);
    }

    pub fn set_trim_out(&mut self, t: u64, now: u64) {
        let min = (self.trim.0 + MIN_TRIM_US.min(self.duration)).min(self.duration);
        self.trim.1 = t.clamp(min, self.duration);
        if self.playhead > self.trim.1 {
            self.playhead = self.trim.1;
        }
        self.restart(now);
    }

    /// I / O keys: trim start or end at the playhead.
    pub fn trim_in_here(&mut self, now: u64) {
        let t = self.playhead;
        self.set_trim_in(t, now);
    }

    pub fn trim_out_here(&mut self, now: u64) {
        let t = self.playhead;
        self.set_trim_out(t, now);
    }

    fn restart(&mut self, now: u64) {
        if self.playing.is_some() {
            self.playhead = self.playhead.clamp(self.trim.0, self.trim.1.saturating_sub(1));
            self.playing = Some((now, self.playhead));
        }
    }

    pub fn fps(&self) -> u32 {
        match self.format {
            Format::Gif => self.gif_fps,
            Format::Mp4 => self.mp4_fps,
        }
    }

    /// Output size in pixels for the current format and size choice (MP4: even, at most
    /// `MP4_MAX_W` wide).
    pub fn out_size(&self) -> (u32, u32) {
        let k = match (self.size, self.format) {
            (Size::Auto, Format::Gif) => 1.0 / self.scale.max(1.0),
            (Size::Auto | Size::Full, _) => 1.0,
            (Size::ThreeQuarters, _) => 0.75,
            (Size::Half, _) => 0.5,
        };
        let (mut w, mut h) = ((self.w as f32 * k).round().max(1.0), (self.h as f32 * k).round().max(1.0));
        if self.format == Format::Mp4 {
            if w > MP4_MAX_W as f32 {
                h = (h * MP4_MAX_W as f32 / w).round();
                w = MP4_MAX_W as f32;
            }
            w = (w as u32 & !1).max(2) as f32;
            h = (h as u32 & !1).max(2) as f32;
        }
        (w as u32, h as u32)
    }
}

/// "0:04.2"
pub fn fmt_us(us: u64) -> String {
    crate::recbar::fmt_time(us / 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model() -> Model {
        // Frames every 100 ms from 0 to 1.9 s; recording 2 s long.
        Model::new((0..20).map(|i| i * 100_000).collect(), 2_000_000, 1280, 720, 1.0)
    }

    #[test]
    fn plays_and_loops_within_trim() {
        let mut m = model();
        m.set_trim_in(500_000, 0);
        m.set_trim_out(1_500_000, 0);
        m.play(10_000_000);
        assert_eq!(m.playhead, 500_000, "starts at the trim start");
        m.update(10_000_000 + 400_000);
        assert_eq!(m.playhead, 900_000);
        assert_eq!(m.frame_index(), 9);
        m.update(10_000_000 + 1_200_000);
        assert_eq!(m.playhead, 700_000, "looped");
        m.pause(10_000_000 + 1_250_000);
        assert!(!m.is_playing());
        assert_eq!(m.playhead, 750_000);
        assert_eq!(m.frame_index(), 7);
    }

    #[test]
    fn steps_by_frame() {
        let mut m = model();
        m.seek(750_000, 0);
        m.step(-1, 0);
        assert_eq!(m.playhead, 700_000, "mid-frame: back to its start");
        m.step(-1, 0);
        assert_eq!(m.playhead, 600_000);
        m.step(1, 0);
        assert_eq!(m.playhead, 700_000);
        m.seek(1_950_000, 0);
        m.step(1, 0);
        assert_eq!(m.playhead, 1_900_000, "last frame stays");
    }

    #[test]
    fn trim_keeps_order_and_minimum() {
        let mut m = model();
        m.seek(1_000_000, 0);
        m.trim_out_here(0);
        m.set_trim_in(1_000_000, 0);
        assert_eq!(m.trim, (900_000, 1_000_000), "at least MIN_TRIM_US apart");
        m.set_trim_out(0, 0);
        assert_eq!(m.trim.1, 1_000_000);
        assert!(m.playhead >= m.trim.0 && m.playhead <= m.trim.1);
    }

    #[test]
    fn output_sizes() {
        let mut m = Model::new(vec![0], 1_000_000, 2880, 1800, 2.0);
        assert_eq!(m.out_size(), (1440, 900), "GIF auto = 96-DPI size");
        m.size = Size::Half;
        assert_eq!(m.out_size(), (1440, 900));
        m.format = Format::Mp4;
        m.size = Size::Auto;
        assert_eq!(m.out_size(), (2880, 1800));
        let mut wide = Model::new(vec![0], 1_000_000, 5120, 1441, 1.0);
        wide.format = Format::Mp4;
        assert_eq!(wide.out_size(), (4096, 1152), "scaled to the encoder limit, even");
    }
}
