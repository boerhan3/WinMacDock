//! Where things go on the Launchpad screen: the pinned apps, the
//! recommendations, every installed app in pages, and the row at the foot.
//! Plain arithmetic, so it can be tested without a window.

use std::ops::Range;

/// Recommendations sit in this many columns.
pub const REC_COLS: usize = 3;

#[derive(Clone, Copy, Debug, Default)]
pub struct Layout {
    pub s: f32,
    pub cols: usize,
    /// Left edge and width of the content.
    pub left: f32,
    pub width: f32,
    pub cell_w: f32,
    pub cell_h: f32,
    pub icon: f32,
    /// Height of a section title; a title sits right above its section.
    pub heading: f32,
    /// First page: rows of pinned apps and where they start.
    pub pin_rows: usize,
    pub pin_top: f32,
    pub rec_rows: usize,
    pub rec_top: f32,
    pub rec_h: f32,
    /// First page: where the installed apps start and how many fit.
    pub all_top: f32,
    pub first: usize,
    /// A page that holds nothing but a grid.
    pub full_top: f32,
    pub full_rows: usize,
    /// Middle of the row with the page dots, the user and the power button.
    pub footer: f32,
}

/// Lay out a screen of `w` by `h` pixels at scale `s` for this many pinned
/// entries and recommendations.
pub fn layout(w: f32, h: f32, s: f32, pinned: usize, recs: usize) -> Layout {
    let cell_w = 136.0 * s;
    let cell_h = 118.0 * s;
    let heading = 30.0 * s;
    let rec_h = 52.0 * s;
    let cols = (((w - 160.0 * s) / cell_w) as usize).clamp(3, 8);
    let width = cols as f32 * cell_w;
    let top = 104.0 * s;
    // The Dock stays in front along the bottom; the foot row sits above it.
    let footer = h - 128.0 * s;
    let bottom = footer - 32.0 * s;
    // Two rows of each section where the screen is tall enough.
    let max_rows = if h / s < 860.0 { 1 } else { 2 };
    let pin_rows = pinned.div_ceil(cols).min(max_rows);
    let rec_rows = recs.div_ceil(REC_COLS).min(max_rows);
    let mut y = top;
    let pin_top = y + heading;
    if pin_rows > 0 {
        y = pin_top + pin_rows as f32 * cell_h;
    }
    let rec_top = y + heading;
    if rec_rows > 0 {
        y = rec_top + rec_rows as f32 * rec_h + 8.0 * s;
    }
    let all_top = y + heading;
    let rows_from = |top: f32| ((bottom - top) / cell_h).max(0.0) as usize;
    let full_top = top + heading;
    Layout {
        s,
        cols,
        left: (w - width) / 2.0,
        width,
        cell_w,
        cell_h,
        icon: 68.0 * s,
        heading,
        pin_rows,
        pin_top,
        rec_rows,
        rec_top,
        rec_h,
        all_top,
        first: rows_from(all_top) * cols,
        full_top,
        full_rows: rows_from(full_top).max(1),
        footer,
    }
}

impl Layout {
    /// Apps on a page that holds nothing but a grid.
    pub fn per_full(&self) -> usize {
        (self.cols * self.full_rows).max(1)
    }

    /// Top-left corner of the icon in cell `i` of a grid starting at `top`.
    pub fn cell(&self, i: usize, top: f32) -> (f32, f32) {
        let (c, r) = (i % self.cols.max(1), i / self.cols.max(1));
        let x = self.left + (c as f32 + 0.5) * self.cell_w - self.icon / 2.0;
        let y = top + r as f32 * self.cell_h + (self.cell_h - self.icon - 26.0 * self.s) / 2.0;
        (x, y)
    }

    /// Pages needed to list `apps` installed apps after the first page's sections.
    pub fn pages(&self, apps: usize) -> usize {
        1 + apps.saturating_sub(self.first).div_ceil(self.per_full())
    }

    /// The installed apps (by position in the list) shown on `page`.
    pub fn page_apps(&self, page: usize, apps: usize) -> Range<usize> {
        let (start, count) = match page {
            0 => (0, self.first),
            p => (self.first + (p - 1) * self.per_full(), self.per_full()),
        };
        start.min(apps)..(start + count).min(apps)
    }

    /// Page and icon corner of installed app number `i`.
    pub fn app_place(&self, i: usize) -> (usize, f32, f32) {
        if i < self.first {
            let (x, y) = self.cell(i, self.all_top);
            return (0, x, y);
        }
        let j = i - self.first;
        let (x, y) = self.cell(j % self.per_full(), self.full_top);
        (1 + j / self.per_full(), x, y)
    }

    /// Rectangle (x, y, w, h) of recommendation `i`.
    pub fn rec(&self, i: usize) -> (f32, f32, f32, f32) {
        let w = self.width / REC_COLS as f32;
        (self.left + (i % REC_COLS) as f32 * w, self.rec_top + (i / REC_COLS) as f32 * self.rec_h, w, self.rec_h)
    }

    /// How many recommendations there is room for.
    pub fn rec_room(&self) -> usize {
        self.rec_rows * REC_COLS
    }
}

/// Where an arrow key leads from the point `from`: the nearest of `points`
/// in the direction (dx, dy). Left and right stay in their row.
pub fn neighbour(points: &[(f32, f32)], from: (f32, f32), dx: i32, dy: i32) -> Option<usize> {
    let (dx, dy) = (dx as f32, dy as f32);
    points
        .iter()
        .enumerate()
        .filter_map(|(i, &(x, y))| {
            let along = (x - from.0) * dx + (y - from.1) * dy;
            let across = ((x - from.0) * dy).abs() + ((y - from.1) * dx).abs();
            (along > 1.0 && (dx == 0.0 || across < 1.0)).then_some((i, along + across / 4.0))
        })
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|p| p.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_hd_holds_two_rows_of_each_section_above_the_foot() {
        let l = layout(1920.0, 1080.0, 1.0, 20, 6);
        assert_eq!((l.cols, l.pin_rows, l.rec_rows), (8, 2, 2));
        // Sections follow each other without overlapping.
        assert!(l.pin_top + 2.0 * l.cell_h <= l.rec_top - l.heading + 0.1);
        assert!(l.rec(5).1 + l.rec_h <= l.all_top - l.heading + 0.1);
        assert!(l.first >= l.cols, "at least one row of installed apps on the first page");
        // The last row ends above the foot row, on every kind of page.
        let rows = l.first / l.cols;
        assert!(l.all_top + rows as f32 * l.cell_h <= l.footer - 22.0);
        assert!(l.full_top + l.full_rows as f32 * l.cell_h <= l.footer - 22.0);
    }

    #[test]
    fn every_app_has_one_place() {
        for (w, h, s) in [(1920.0, 1080.0, 1.0), (1366.0, 768.0, 1.0), (2560.0, 1440.0, 1.5), (1280.0, 600.0, 1.0), (800.0, 480.0, 1.0)] {
            let l = layout(w, h, s, 9, 4);
            for apps in [0usize, 1, 7, 50, 213] {
                let mut next = 0;
                for page in 0..l.pages(apps) {
                    let r = l.page_apps(page, apps);
                    assert_eq!(r.start, next, "{w}x{h}: page {page} of {apps}");
                    assert!(page == 0 || !r.is_empty(), "{w}x{h}: page {page} of {apps} is empty");
                    for i in r.clone() {
                        assert_eq!(l.app_place(i).0, page);
                    }
                    next = r.end;
                }
                assert_eq!(next, apps, "{w}x{h}: {apps} apps");
            }
        }
    }

    #[test]
    fn no_sections_means_a_first_page_of_apps_only() {
        let l = layout(1920.0, 1080.0, 1.0, 0, 0);
        assert_eq!((l.pin_rows, l.rec_rows), (0, 0));
        assert_eq!(l.first, l.per_full());
        assert_eq!(l.rec_room(), 0);
    }

    #[test]
    fn a_low_screen_keeps_one_row_of_each_section() {
        let l = layout(1366.0, 768.0, 1.0, 30, 6);
        assert_eq!((l.pin_rows, l.rec_rows, l.rec_room()), (1, 1, 3));
    }

    #[test]
    fn arrows_go_to_the_nearest_neighbour() {
        // Two rows of three, and one wide item below.
        let p = [(0.0, 0.0), (10.0, 0.0), (20.0, 0.0), (0.0, 10.0), (10.0, 10.0), (20.0, 10.0), (4.0, 20.0)];
        assert_eq!(neighbour(&p, p[0], 1, 0), Some(1));
        assert_eq!(neighbour(&p, p[2], 1, 0), None);
        assert_eq!(neighbour(&p, p[1], 0, 1), Some(4));
        assert_eq!(neighbour(&p, p[4], 0, 1), Some(6));
        assert_eq!(neighbour(&p, p[6], 0, -1), Some(3));
        assert_eq!(neighbour(&p, p[3], -1, 0), None);
    }
}
