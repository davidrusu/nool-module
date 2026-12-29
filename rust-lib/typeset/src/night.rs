//! Colors a writer chose on a light page, on a dark one.
//!
//! The ink is the page's own and follows it. What is given a color does not: a table with a pale
//! ground for its header would have light words on it. So on a dark page a light ground is as dark
//! as it was light, and dark words and lines as light, each keeping its hue. Pictures stay.

use typst::layout::{Frame, FrameItem};
use typst::visualize::{Color, FixedStroke, Paint, ProcessColor};

/// A ground at least this light is turned, and words and lines darker than `DARK`.
const LIGHT: f32 = 0.65;
const DARK: f32 = 0.62;
/// As wide and high, in points, as a mark is at most.
const MARK: f64 = 9.0;

/// Whether what is written with this ink (`#rrggbb`) stands on a dark page.
pub(crate) fn dark(ink: &str) -> bool {
    ink.parse::<Color>().is_ok_and(|c| c.to_oklch().l > 0.6)
}

pub(crate) fn turned(mut frame: Frame) -> Frame {
    turn(&mut frame);
    frame
}

fn turn(frame: &mut Frame) {
    frame.retain(|item| {
        match item {
            FrameItem::Group(g) => turn(&mut g.frame),
            FrameItem::Text(t) => {
                word(&mut t.fill);
                t.stroke.as_mut().into_iter().for_each(line);
            }
            FrameItem::Shape(s, _) => {
                // A small one is a mark, as a point of a plot is, with nothing written on it.
                let size = s.geometry.bbox(None).size();
                let mark = size.x.to_pt().max(size.y.to_pt()) < MARK;
                s.fill.as_mut().into_iter().for_each(if mark { word } else { ground });
                s.stroke.as_mut().into_iter().for_each(line);
            }
            _ => {}
        }
        true
    });
}

fn line(stroke: &mut FixedStroke) {
    word(&mut stroke.paint);
}

fn word(paint: &mut Paint) {
    at(paint, |l| if l < DARK { 0.95 - 0.45 * l } else { l });
}

/// White is a little lighter than the page, so that it is still a ground.
fn ground(paint: &mut Paint) {
    at(paint, |l| if l > LIGHT { 0.28 + (1.0 - l) * 0.5 } else { l });
}

fn at(paint: &mut Paint, f: impl Fn(f32) -> f32) {
    let Paint::Solid(color) = paint else { return };
    let mut c = color.to_oklch();
    let l = f(c.l);
    if l != c.l {
        c.l = l;
        *color = Color::Process(ProcessColor::Oklch(c));
    }
}
