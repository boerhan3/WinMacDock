//! Small extras that sit on top of the Dock: a pixel-art cat and bars that
//! move with the sound the PC is playing. Both are our own drawings; the bars
//! read only the output level (IAudioMeterInformation), nothing is recorded.

use std::time::Instant;

use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::{eMultimedia, eRender, IMMDeviceEnumerator, MMDeviceEnumerator};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};

use crate::app::Ctx;
use crate::util::{rect, rgba};

/// How often `tick` runs, in milliseconds.
pub const TICK_MS: u32 = 110;

const BARS: usize = 5;

/// The cat, front on. k outline, o fur, w cream, p pink, e eye.
const CAT: [&str; 11] = [
    "..k.......k..",
    ".kpk.....kpk.",
    ".kook...kook.",
    ".koookkkoook.",
    ".koooooooook.",
    ".kooeoooeook.",
    ".kooowpwoook.",
    ".koowwwwwook.",
    "..kowwwwwok..",
    "..koooooook..",
    "..kkkkkkkkk..",
];
const CAT_W: f32 = 13.0;
const CAT_H: f32 = 11.0;

#[derive(Clone, Copy, PartialEq)]
enum Pose {
    Sit,
    Walk,
    Dance,
    Sleep,
}

pub struct Fun {
    mascot: bool,
    bars: bool,
    meter: Option<IAudioMeterInformation>,
    meter_at: Option<Instant>,
    level: [f32; BARS],
    /// Sound was heard this recently.
    heard: Option<Instant>,
    ticks: u32,
    seed: u32,
    pose: Pose,
    /// Where the cat is and where it is going, 0..1 along its stretch of the Dock.
    at: f32,
    goal: f32,
    up: bool,
    eyes_shut: bool,
    next_walk: u32,
    /// Nothing is moving: `tick` can run less often.
    quiet: bool,
}

impl Fun {
    pub fn new(cx: &Ctx) -> Self {
        Self {
            mascot: cx.cfg.dock.mascot,
            bars: cx.cfg.dock.music_bars,
            meter: None,
            meter_at: None,
            level: [0.0; BARS],
            heard: None,
            ticks: 0,
            seed: 0x2545_f491,
            pose: Pose::Sit,
            at: 0.2,
            goal: 0.2,
            up: false,
            eyes_shut: false,
            next_walk: 120,
            quiet: false,
        }
    }

    /// For a Dock on another display: the music bars, but one cat is enough.
    pub fn without_mascot(mut self) -> Self {
        self.mascot = false;
        self
    }

    pub fn enabled(&self) -> bool {
        self.mascot || self.bars
    }

    /// How long to wait before the next `tick`, in milliseconds.
    pub fn interval(&self) -> u32 {
        if self.quiet { TICK_MS * 3 } else { TICK_MS }
    }

    fn random(&mut self) -> f32 {
        self.seed = self.seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (self.seed >> 8) as f32 / (1u32 << 24) as f32
    }

    /// The loudest sample the default speakers played just now, 0..1.
    fn peak(&mut self) -> f32 {
        // The default device can change (headphones plugged in): look again now and then.
        // (A PC without speakers is asked again at the same pace, not every tick.)
        if self.meter_at.is_none_or(|t| t.elapsed().as_secs() >= 10) {
            self.meter_at = Some(Instant::now());
            self.meter = unsafe {
                CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .and_then(|e| e.GetDefaultAudioEndpoint(eRender, eMultimedia))
                    .and_then(|d| d.Activate::<IAudioMeterInformation>(CLSCTX_ALL, None))
                    .ok()
            };
        }
        self.meter.as_ref().and_then(|m| unsafe { m.GetPeakValue().ok() }).unwrap_or(0.0)
    }

    /// Advance one step; true if something on screen changed.
    pub fn tick(&mut self) -> bool {
        // A slow tick counts for the fast ones it stands in for.
        self.ticks = self.ticks.wrapping_add(if self.quiet { 3 } else { 1 });
        let mut changed = false;
        let peak = self.peak();
        if peak > 0.004 {
            self.heard = Some(Instant::now());
        }
        let playing = self.heard.is_some_and(|t| t.elapsed().as_millis() < 1500);

        if self.bars {
            for i in 0..BARS {
                // One level for all bars; each takes its own share of it so they differ.
                let want = if playing { (peak * (0.45 + 0.75 * self.random())).min(1.0) } else { 0.0 };
                let old = self.level[i];
                // Rise fast, fall slowly, like a level meter.
                self.level[i] = if want > old { old + (want - old) * 0.7 } else { old + (want - old) * 0.28 };
                if self.level[i] < 0.01 {
                    self.level[i] = 0.0;
                }
                changed |= (self.level[i] - old).abs() > 0.004;
            }
        }

        if self.mascot {
            let before = (self.pose, self.at, self.up, self.eyes_shut);
            let pose = if playing {
                Pose::Dance
            } else if crate::util::user_idle_ms() / 1000 >= 120 {
                Pose::Sleep
            } else if (self.goal - self.at).abs() > 0.004 {
                Pose::Walk
            } else {
                Pose::Sit
            };
            self.pose = pose;
            match pose {
                Pose::Dance => {
                    if self.ticks % 3 == 0 {
                        self.up = !self.up; // only runs at the fast pace
                    }
                    self.eyes_shut = false;
                }
                Pose::Sleep => {
                    self.up = false;
                    self.eyes_shut = true;
                }
                Pose::Walk => {
                    let step = 0.012f32.min((self.goal - self.at).abs());
                    self.at += step * (self.goal - self.at).signum();
                    if self.ticks % 2 == 0 {
                        self.up = !self.up;
                    }
                    self.eyes_shut = false;
                }
                Pose::Sit => {
                    self.up = false;
                    // A blink every few seconds, and a stroll now and then.
                    self.eyes_shut = self.ticks % 43 < 3;
                    if self.ticks >= self.next_walk {
                        self.goal = self.random();
                        self.next_walk = self.ticks + 180 + (self.random() * 360.0) as u32;
                    }
                }
            }
            changed |= before != (self.pose, self.at, self.up, self.eyes_shut);
        }
        let still = !self.mascot || matches!(self.pose, Pose::Sit | Pose::Sleep);
        self.quiet = !playing && still && self.level.iter().all(|&l| l == 0.0);
        changed
    }

    /// Draw on top of the Dock panel (`px`, `py` its top-left, `pw` its width).
    /// Draw on top of a panel whose upper edge starts at (px, py) and is
    /// `pw` long. `narrow`: that edge is only one icon long (a Dock at a side).
    pub fn draw(&self, cx: &mut Ctx, px: f32, py: f32, pw: f32, narrow: bool) {
        let a = 1.0;
        let s = cx.s;
        // A narrow edge has room for one of the two; the cat wins.
        if self.bars && !(narrow && self.mascot) && self.level.iter().any(|&l| l > 0.0) {
            let (bw, gap, max_h) = (3.0 * s, 2.0 * s, 16.0 * s);
            let all = BARS as f32 * (bw + gap);
            let right = if narrow { px + (pw + all) / 2.0 } else { px + pw - 18.0 * s };
            // The bars stand in front of whatever window is behind the Dock:
            // white with a dark rim reads on any of them.
            let (c, rim) = (rgba(1.0, 1.0, 1.0, 0.95 * a), rgba(0.0, 0.0, 0.0, 0.45 * a));
            for (i, &l) in self.level.iter().enumerate() {
                let h = (2.0 * s + l * max_h).round();
                let x = (right - (BARS - i) as f32 * (bw + gap)).round();
                cx.gfx.fill_rrect(rect(x - 1.0, py - h - 1.0, bw + 2.0, h + 1.0), 1.0 * s, rim);
                cx.gfx.fill_rrect(rect(x, py - h, bw, h), 1.0 * s, c);
            }
        }
        if self.mascot {
            // Whole screen pixels per cat pixel keep the art crisp.
            let unit = (cx.cfg.dock.icon_size * s * 0.045).round().max(1.0);
            let (w, h) = (CAT_W * unit, CAT_H * unit);
            let stretch = (pw * 0.4 - w).max(0.0);
            let x = if narrow { (px + (pw - w) / 2.0).round() } else { (px + 16.0 * s + self.at * stretch).round() };
            let y = (py - h + unit - if self.up { unit } else { 0.0 }).round();
            for (row, line) in CAT.iter().enumerate() {
                for (col, ch) in line.bytes().enumerate() {
                    let c = match ch {
                        b'k' => rgba(0.16, 0.12, 0.10, a),
                        b'o' => rgba(0.96, 0.62, 0.22, a),
                        b'w' => rgba(1.0, 0.95, 0.86, a),
                        b'p' => rgba(0.98, 0.62, 0.66, a),
                        b'e' if self.eyes_shut => rgba(0.55, 0.33, 0.12, a),
                        b'e' => rgba(0.10, 0.10, 0.12, a),
                        _ => continue,
                    };
                    cx.gfx.fill_rect(rect(x + col as f32 * unit, y + row as f32 * unit, unit, unit), c);
                }
            }
            if self.pose == Pose::Sleep {
                let c = if cx.dark { rgba(1.0, 1.0, 1.0, 0.8 * a) } else { rgba(0.1, 0.1, 0.12, 0.7 * a) };
                let lift = ((self.ticks / 6) % 3) as f32 * unit;
                cx.gfx.text("z", 9.0 * s, 700, rect(x + w, y - 6.0 * s - lift, 12.0 * s, 12.0 * s), -1, c);
            }
        }
    }
}
