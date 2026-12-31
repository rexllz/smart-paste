//! Join frames of a scrolling area into one long picture.
//!
//! Frames are compared by brightness, not for equality: behind a translucent window the
//! wallpaper stays in place while the text moves, and at fractional scales text is drawn a
//! little differently at each position. The distance with the smallest difference wins.

/// Brightness samples per row. Each is the mean of a run of pixels, so thin strokes count.
const BINS: usize = 128;
/// Two frames must share at least this part of their height to be lined up.
const MIN_OVERLAP: usize = 8;
/// One part in this many of the changed rows is added to every overlap as rows that did
/// not fit, so that short overlaps count for less.
const DOUBT: usize = 12;
/// A scroll must at least halve the difference that "nothing moved" leaves.
const GAIN: f64 = 0.5;
/// If no more than this share of the rows changed and no scroll explains it, it is a
/// blinking cursor or a clock, not movement.
const NOISE_ROWS: usize = 20;

/// A fixed footer is at most one part in this many of the area.
const MAX_FOOT: usize = 4;

type Row = [u8; BINS];

/// A picture in RGB, three bytes per pixel.
#[derive(Clone, PartialEq)]
pub struct Frame {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u8>,
}

impl Frame {
    fn rows(&self, from: usize, to: usize) -> &[u8] {
        &self.px[from * self.w * 3..to * self.w * 3]
    }

    /// Swap x and y, so sideways scrolling can be joined as if it were vertical.
    pub fn transposed(&self) -> Frame {
        let mut px = vec![0; self.px.len()];
        for y in 0..self.h {
            for x in 0..self.w {
                let (from, to) = ((y * self.w + x) * 3, (x * self.h + y) * 3);
                px[to..to + 3].copy_from_slice(&self.px[from..from + 3]);
            }
        }
        Frame {
            w: self.h,
            h: self.w,
            px,
        }
    }
}

fn signature(frame: &Frame) -> Vec<Row> {
    (0..frame.h)
        .map(|y| {
            let row = frame.rows(y, y + 1);
            let mut bins = [0; BINS];
            for (k, bin) in bins.iter_mut().enumerate() {
                let from = k * frame.w / BINS;
                let to = ((k + 1) * frame.w / BINS).max(from + 1).min(frame.w);
                let pixels = row[from.min(to) * 3..to * 3].as_chunks::<3>().0;
                let sum: usize = pixels
                    .iter()
                    .map(|&[r, g, b]| (2 * r as usize + 5 * g as usize + b as usize) / 8)
                    .sum();
                *bin = (sum / pixels.len().max(1)) as u8;
            }
            bins
        })
        .collect()
}

#[derive(Debug, PartialEq)]
pub enum Step {
    /// Nothing moved: the end of the page.
    Same,
    /// The content moved up by this many rows.
    Moved(usize),
    /// The two frames do not line up.
    Lost,
}

/// How far did the content move up between `old` and `new`? `hint` is the expected distance
/// and decides between equally good answers, as on a page of identical lines.
fn offset(old: &[Row], new: &[Row], hint: Option<usize>) -> Step {
    let h = old.len();
    // Rows that did not change are a fixed header, footer or blank space. They say nothing
    // about the distance and would speak against every scroll, so leave them out.
    let moving: Vec<bool> = (0..h).map(|y| old[y] != new[y]).collect();
    let changed = moving.iter().filter(|&&m| m).count();
    if changed == 0 {
        return Step::Same;
    }
    // Brightness difference if the content moved up by `d` rows: the sum over the rows
    // that both frames show, and how many rows that is.
    let sum = |d: usize| {
        let (mut sum, mut rows) = (0u64, 0u64);
        for y in 0..h - d {
            if moving[y] && moving[y + d] {
                sum += old[y + d]
                    .iter()
                    .zip(&new[y])
                    .map(|(&a, &b)| u64::from(a.abs_diff(b)))
                    .sum::<u64>();
                rows += 1;
            }
        }
        (rows as usize >= (changed / MIN_OVERLAP).max(1)).then_some((sum as f64 / BINS as f64, rows as f64))
    };
    let still = sum(0).map_or(0.0, |(sum, rows)| sum / rows);
    // The mean per sample, but a distance that only a few rows speak for is trusted less:
    // it counts as if `doubt` more rows had not fitted at all. Otherwise a short overlap
    // that happens to be nearly blank beats the true distance.
    let doubt = (changed / DOUBT).max(1) as f64;
    // Distance, plain mean, and the mean with the doubt added.
    let scores: Vec<(usize, f64, f64)> = (1..=h - h / MIN_OVERLAP)
        .filter_map(|d| sum(d).map(|(sum, rows)| (d, sum / rows, (sum + still * doubt) / (rows + doubt))))
        .collect();
    let best = scores.iter().min_by(|a, b| a.2.total_cmp(&b.2));
    if let Some(&(_, best, _)) = best
        && best < still * GAIN
    {
        let near = |d: usize| hint.map_or(0, |hint| d.abs_diff(hint));
        // Only distances that fit as well as the best one count as equal: behind a
        // translucent window the backdrop adds the same error everywhere, and a looser
        // limit would let the hint pick a distance where a few lines of text do not fit.
        let close = scores.iter().filter(|&&(_, s, _)| s <= best * 1.02 + 0.02);
        let pick = close.min_by(|a, b| (near(a.0), a.2, a.0).partial_cmp(&(near(b.0), b.2, b.0)).unwrap());
        return Step::Moved(pick.unwrap().0);
    }
    if changed * NOISE_ROWS <= h {
        Step::Same
    } else {
        Step::Lost
    }
}

pub struct Stitcher {
    w: usize,
    h: usize,
    out: Vec<u8>,
    last: Vec<Row>,
    /// Height of the fixed footer, as far as seen.
    foot: usize,
}

impl Stitcher {
    pub fn new(first: &Frame) -> Self {
        Self {
            w: first.w,
            h: first.h,
            out: first.px.clone(),
            last: signature(first),
            foot: 0,
        }
    }

    pub fn height(&self) -> usize {
        self.out.len() / (self.w * 3)
    }

    /// Add the next frame. Only new rows are appended.
    pub fn push(&mut self, frame: &Frame, hint: Option<usize>) -> Step {
        let sig = signature(frame);
        let step = offset(&self.last, &sig, hint);
        if let Step::Moved(d) = step {
            // Rows at the bottom that stayed in place are a fixed footer (or blank, which
            // comes to the same). Take them off and put them back below the new rows.
            // Remember the tallest footer seen: in a single pair it can look shorter, when
            // something passes over it, and then a copy of it would stay in the picture.
            // Taking off more rows than the footer has is harmless, because the same rows
            // come back from the new frame.
            let still = (0..self.h).rev().take_while(|&y| self.last[y] == sig[y]).count();
            self.foot = self.foot.max(still.min(self.h / MAX_FOOT));
            let fixed = self.foot.min(self.h - d);
            self.out.truncate(self.out.len() - fixed * self.w * 3);
            self.out.extend_from_slice(frame.rows(self.h - fixed - d, self.h));
            self.last = sig;
        }
        step
    }

    /// The picture so far: pixels, width and height.
    pub fn so_far(&self) -> (&[u8], usize, usize) {
        (&self.out, self.w, self.height())
    }

    pub fn finish(self) -> Frame {
        Frame {
            w: self.w,
            h: self.out.len() / (self.w * 3),
            px: self.out,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tall page where every pixel differs, so any mistake shows.
    fn noise(w: usize, h: usize, mut seed: u32) -> Frame {
        let mut px = Vec::with_capacity(w * h * 3);
        for _ in 0..w * h * 3 {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            px.push((seed >> 24) as u8);
        }
        Frame { w, h, px }
    }

    fn view(page: &Frame, top: usize, h: usize) -> Frame {
        Frame {
            w: page.w,
            h,
            px: page.rows(top, top + h).to_vec(),
        }
    }

    #[test]
    fn joins_uneven_steps_back_into_the_page() {
        let page = noise(64, 500, 7);
        let mut stitcher = Stitcher::new(&view(&page, 0, 100));
        for top in [30, 75, 140, 200, 285, 370, 400] {
            let before = stitcher.height();
            assert_eq!(
                stitcher.push(&view(&page, top, 100), None),
                Step::Moved(top + 100 - before)
            );
        }
        assert_eq!(stitcher.push(&view(&page, 400, 100), None), Step::Same);
        assert!(stitcher.finish() == page);
    }

    #[test]
    fn keeps_a_fixed_header_and_footer_once() {
        let page = noise(64, 400, 7);
        let bars = noise(64, 20, 99);
        let shot = |top: usize| {
            let mut px = bars.rows(0, 10).to_vec();
            px.extend_from_slice(page.rows(top, top + 80));
            px.extend_from_slice(bars.rows(10, 20));
            Frame { w: 64, h: 100, px }
        };
        let mut stitcher = Stitcher::new(&shot(0));
        for top in [40, 80, 140, 200, 260, 320] {
            assert!(matches!(stitcher.push(&shot(top), None), Step::Moved(_)));
        }
        let mut want = bars.rows(0, 10).to_vec();
        want.extend_from_slice(&page.px);
        want.extend_from_slice(bars.rows(10, 20));
        assert!(stitcher.finish().px == want);
    }

    #[test]
    fn a_footer_that_is_covered_for_one_frame_leaves_no_copy() {
        let (page, bars) = (noise(64, 400, 7), noise(64, 10, 99));
        let shot = |top: usize, covered: bool| {
            let mut px = page.rows(top, top + 90).to_vec();
            px.extend_from_slice(bars.rows(0, 10));
            if covered {
                px[95 * 64 * 3..96 * 64 * 3].fill(0);
            }
            Frame { w: 64, h: 100, px }
        };
        let mut stitcher = Stitcher::new(&shot(0, false));
        for (top, covered) in [
            (40, false),
            (80, true),
            (130, false),
            (190, false),
            (250, false),
            (310, false),
        ] {
            assert!(matches!(stitcher.push(&shot(top, covered), None), Step::Moved(_)));
        }
        let mut want = page.px.clone();
        want.extend_from_slice(bars.rows(0, 10));
        assert!(stitcher.finish().px == want);
    }

    #[test]
    fn a_scrollbar_does_not_break_the_match() {
        let page = noise(64, 300, 7);
        let shot = |top: usize| {
            let mut frame = view(&page, top, 100);
            // The thumb sits in the last columns and moves with the position.
            for y in top / 3..top / 3 + 30 {
                frame.px[(y * 64 + 62) * 3..(y * 64 + 64) * 3].fill(200);
            }
            frame
        };
        let mut stitcher = Stitcher::new(&shot(0));
        assert_eq!(stitcher.push(&shot(45), None), Step::Moved(45));
        assert_eq!(stitcher.push(&shot(90), None), Step::Moved(45));
    }

    #[test]
    fn the_hint_picks_among_identical_lines() {
        // The same 10 rows again and again: 3, 13, 23, ... all fit equally well.
        let page = Frame {
            w: 64,
            h: 400,
            px: noise(64, 10, 7).px.repeat(40),
        };
        let (old, new) = (signature(&view(&page, 0, 200)), signature(&view(&page, 43, 200)));
        assert_eq!(offset(&old, &new, Some(42)), Step::Moved(43));
        assert_eq!(offset(&old, &new, None), Step::Moved(3));
    }

    #[test]
    fn a_fixed_backdrop_behind_the_text_does_not_break_the_match() {
        // A translucent window: the page moves, a faint picture behind it stays.
        let (page, backdrop) = (noise(64, 300, 7), noise(64, 100, 5));
        let shot = |top: usize| {
            let mut frame = view(&page, top, 100);
            frame
                .px
                .iter_mut()
                .zip(&backdrop.px)
                .for_each(|(p, &b)| *p = (*p as u16 * 3 / 4 + b as u16 / 8) as u8);
            frame
        };
        let mut stitcher = Stitcher::new(&shot(0));
        assert_eq!(stitcher.push(&shot(37), None), Step::Moved(37));
        assert_eq!(stitcher.push(&shot(90), Some(50)), Step::Moved(53));
    }

    #[test]
    fn unrelated_frames_are_lost_and_noise_is_not_a_scroll() {
        let (a, b) = (noise(64, 100, 7), noise(64, 100, 3));
        assert_eq!(Stitcher::new(&a).push(&b, None), Step::Lost);
        let mut blink = a.clone();
        blink.px[5000] ^= 0xff;
        assert_eq!(Stitcher::new(&a).push(&blink, None), Step::Same);
    }

    #[test]
    fn transposing_twice_gives_the_same_picture() {
        let frame = noise(7, 5, 7);
        let turned = frame.transposed();
        assert_eq!((turned.w, turned.h), (5, 7));
        assert!(turned.transposed() == frame);
    }

    #[test]
    fn a_short_blank_overlap_does_not_beat_the_true_distance() {
        // Lines of text with wide blank gaps, as in a terminal: far more of the page is
        // blank than not, so a large distance finds a few blank rows that fit perfectly.
        let line = |i: usize| -> Vec<u8> {
            let lit = i % 40 < 6;
            (0..60)
                .flat_map(|x| {
                    if lit && (x * 31 + i * i * 17) % 11 < 4 {
                        [230u8; 3]
                    } else {
                        [20u8; 3]
                    }
                })
                .collect()
        };
        let frame = |top: usize| Frame {
            w: 60,
            h: 400,
            px: (top..top + 400).flat_map(line).collect(),
        };
        // A little noise in the true overlap, none in the blank rows.
        let mut new = frame(1050);
        for y in (0..400).step_by(3) {
            new.px[y * 180 + 30] ^= 8;
        }
        assert_eq!(
            offset(&signature(&frame(1000)), &signature(&new), None),
            Step::Moved(50)
        );
    }
}
