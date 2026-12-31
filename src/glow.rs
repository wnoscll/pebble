//! The glow around the line of lyrics that is sung.

use crate::light::EDGE;
use crate::GlowLine;
use slint::platform::WindowEvent;
use slint::{Color, ComponentHandle, Image, PhysicalSize, Rgba8Pixel, SharedPixelBuffer, SharedString};
use std::cell::RefCell;

/// How far the glow reaches around the text, as in lyrics.slint.
const ROOM: f32 = 24.0;
/// The size of the letters and the height of a row, as in lyrics.slint.
const FONT: f32 = 26.0;
const ROW: f32 = FONT * 1.33;
/// So many pixels of the screen share one of the glow: it is soft enough.
const COARSE: usize = 2;
/// How soft it is, before screen scaling.
const SOFT: f32 = 6.5;
const STRENGTH: f32 = 1.9;
/// What is left of the glow at letters that were sung a while ago, and how many
/// letters that takes.
const REST: f32 = 0.4;
const TRAIL: f32 = 14.0;
/// The line that is sung and those that still fade.
const KEPT: usize = 3;

type Key = (SharedString, u32, u32, u32);

thread_local! {
    static SHAPES: RefCell<Vec<(Key, Shape)>> = const { RefCell::new(Vec::new()) };
    static STAGE: RefCell<Option<GlowLine>> = const { RefCell::new(None) };
}

struct Row {
    /// Where its letters begin and end, and how much text lies in the rows before.
    left: f32,
    right: f32,
    before: f32,
}

/// The letters of a line, as large as its glow.
struct Shape {
    ink: Vec<f32>,
    width: usize,
    height: usize,
    /// Where the first row begins, and how high they are.
    top: f32,
    row: f32,
    rows: Vec<Row>,
    letters: f32,
    soft: usize,
}

/// The glow of a line of which so many letters have been sung. A new line has
/// none until its letters have been drawn, a moment later.
pub fn paint(line: &SharedString, sung: f32, color: Color, width: f32, height: f32, scale: f32) -> Image {
    if line.is_empty() || !(1.0..4000.0).contains(&width) || !(1.0..4000.0).contains(&height) {
        return Image::default();
    }
    let key: Key = (line.clone(), width.round() as u32, height.round() as u32, (scale * 100.0) as u32);
    let known = SHAPES.with_borrow(|shapes| shapes.iter().find(|(k, _)| *k == key).map(|(_, s)| s.paint(sung, color)));
    known.unwrap_or_else(|| {
        // Not now: this is asked while the window itself is being drawn.
        slint::Timer::single_shot(std::time::Duration::ZERO, move || prepare(key, width, height, scale));
        Image::default()
    })
}

/// Lets go of everything, for when no lyrics are open.
pub fn forget() {
    SHAPES.take();
    STAGE.take();
}

fn prepare(key: Key, width: f32, height: f32, scale: f32) {
    if SHAPES.with_borrow(|shapes| shapes.iter().any(|(k, _)| *k == key)) {
        return;
    }
    let Some(picture) = draw(&key.0, width, height, scale) else { return };
    let shape = Shape::new(&picture, key.0.chars().count(), height, scale);
    SHAPES.with_borrow_mut(|shapes| {
        shapes.truncate(KEPT - 1);
        shapes.insert(0, (key, shape));
    });
}

/// Draws the line in a window that is never shown.
fn draw(line: &SharedString, width: f32, height: f32, scale: f32) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    STAGE.with_borrow_mut(|stage| {
        if stage.is_none() {
            *stage = GlowLine::new().ok();
        }
        let stage = stage.as_ref()?;
        stage.set_line(line.clone());
        stage.set_wide(width);
        stage.set_font(FONT);
        stage.set_room(ROOM);
        let window = stage.window();
        window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: scale });
        let pixels = |length: f32| ((length + 2.0 * ROOM) * scale).ceil() as u32;
        window.set_size(PhysicalSize::new(pixels(width), pixels(height)));
        window.take_snapshot().ok()
    })
}

impl Shape {
    fn new(picture: &SharedPixelBuffer<Rgba8Pixel>, letters: usize, height: f32, scale: f32) -> Self {
        let coarse = scale / COARSE as f32;
        let line = picture.width() as usize;
        let (width, high) = (line.div_ceil(COARSE), (picture.height() as usize).div_ceil(COARSE));
        let mut ink = vec![0.0f32; width * high];
        for (i, pixel) in picture.as_slice().iter().enumerate() {
            let (x, y) = (i % line, i / line);
            ink[y / COARSE * width + x / COARSE] += f32::from(pixel.a) / (255 * COARSE * COARSE) as f32;
        }
        let count = (height / ROW).round().max(1.0);
        let (top, row) = (ROOM * coarse, height / count * coarse);
        let mut before = 0.0;
        let rows = (0..count as usize)
            .map(|r| {
                let from = (top + row * r as f32) as usize;
                let to = ((top + row * (r + 1) as f32) as usize).min(high);
                let has_ink = |x: &usize| (from..to).any(|y| ink[y * width + x] > 0.2);
                let left = (0..width).find(has_ink).unwrap_or(0) as f32;
                let right = (0..width).rev().find(has_ink).map_or(left, |x| x as f32 + 1.0);
                before += right - left;
                Row { left, right, before: before - (right - left) }
            })
            .collect();
        let soft = (SOFT * coarse / 2.0).round().max(1.0) as usize;
        Shape { ink, width, height: high, top, row, rows, letters: letters as f32, soft }
    }

    fn paint(&self, sung: f32, color: Color) -> Image {
        let mut light = self.lit(sung);
        for _ in 0..3 {
            soften(&mut light, self.width, self.soft);
        }
        let color = [color.red(), color.green(), color.blue()].map(f32::from);
        let mut picture = SharedPixelBuffer::<Rgba8Pixel>::new(self.width as u32, self.height as u32);
        for (to, light) in picture.make_mut_slice().iter_mut().zip(light) {
            let a = (light * STRENGTH).min(0.85);
            let [r, g, b] = color.map(|c| (c * a) as u8);
            *to = Rgba8Pixel { r, g, b, a: (255.0 * a) as u8 };
        }
        Image::from_rgba8_premultiplied(picture)
    }

    /// The letters, each as bright as its light is now.
    fn lit(&self, sung: f32) -> Vec<f32> {
        let mut light = vec![0.0; self.ink.len()];
        let all = self.rows.last().map_or(0.0, |r| r.before + r.right - r.left);
        let letter = (all / self.letters).max(0.01);
        // As in light::paint, in the middle of its edge.
        let front = (sung / self.letters).min(1.0) * (self.letters + EDGE) - EDGE / 2.0;
        // A line that is over glows evenly while it fades.
        let over = sung > self.letters;
        for (y, line) in light.chunks_mut(self.width).enumerate() {
            let r = ((y as f32 - self.top) / self.row).max(0.0) as usize;
            let row = &self.rows[r.min(self.rows.len() - 1)];
            for x in row.left as usize..row.right as usize {
                let behind = front - (row.before + x as f32 - row.left) / letter;
                let strength = if over { REST } else { strength(behind) };
                line[x] = self.ink[y * self.width + x] * strength;
            }
        }
        light
    }
}

/// How bright a letter is that lies so many letters behind the light.
fn strength(behind: f32) -> f32 {
    let come = ((behind + EDGE / 2.0) / EDGE).clamp(0.0, 1.0);
    let gone = ((behind - EDGE / 2.0) / TRAIL).clamp(0.0, 1.0);
    come * come * (3.0 - 2.0 * come) * (1.0 - (1.0 - REST) * gone)
}

/// Spreads every value over its neighbors, along the lines and across them.
fn soften(values: &mut [f32], width: usize, radius: usize) {
    let height = values.len() / width;
    let share = 1.0 / (2 * radius + 1) as f32;
    let mut old = vec![0.0; width.max(height)];
    let mut pass = |start: usize, step: usize, count: usize| {
        let old = &mut old[..count];
        old.iter_mut().enumerate().for_each(|(i, o)| *o = values[start + i * step]);
        let mut sum: f32 = old.iter().take(radius).sum();
        for i in 0..count {
            sum += old.get(i + radius).unwrap_or(&0.0);
            values[start + i * step] = (sum * share).max(0.0);
            sum -= if i >= radius { old[i - radius] } else { 0.0 };
        }
    };
    (0..height).for_each(|y| pass(y * width, 1, width));
    (0..width).for_each(|x| pass(x, width, height));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two rows of ink, the second one half as long.
    fn shape() -> Shape {
        let (width, height) = (200, (2.0 * ROW) as u32);
        let mut picture = SharedPixelBuffer::<Rgba8Pixel>::new(width + 48, height + 48);
        for (i, pixel) in picture.make_mut_slice().iter_mut().enumerate() {
            let (x, y) = (i as f32 % (width + 48) as f32 - ROOM, (i / (width as usize + 48)) as f32 - ROOM);
            let end = if y < ROW { 200.0 } else { 100.0 };
            let inside = (0.0..end).contains(&x) && (0.0..2.0 * ROW).contains(&y) && y % ROW > 8.0 && y % ROW < 26.0;
            pixel.a = if inside { 255 } else { 0 };
        }
        Shape::new(&picture, 30, 2.0 * ROW, 1.0)
    }

    fn at(shape: &Shape, light: &[f32], x: f32, row: f32) -> f32 {
        light[(shape.top + shape.row * (row + 0.5)) as usize * shape.width + ((ROOM + x) / 2.0) as usize]
    }

    #[test]
    fn follows_the_words_through_all_rows() {
        let shape = shape();
        assert_eq!(shape.rows.len(), 2);
        assert_eq!((shape.rows[1].before, shape.rows[1].right - shape.rows[1].left), (100.0, 50.0));
        // 30 letters on 300 px: the light is at the 10th.
        let light = shape.lit(10.0);
        assert!(at(&shape, &light, 60.0, 0.0) > 0.7);
        assert!(at(&shape, &light, 190.0, 0.0) < 0.05 && at(&shape, &light, 50.0, 1.0) == 0.0);
        let light = shape.lit(28.0);
        assert!(at(&shape, &light, 60.0, 1.0) > 0.9 && at(&shape, &light, 5.0, 0.0) <= REST + 0.01);
        assert!(shape.lit(0.0).iter().all(|l| *l < 0.2));
        let over = shape.lit(9999.0);
        assert_eq!(at(&shape, &over, 60.0, 1.0), at(&shape, &over, 60.0, 0.0));
    }

    #[test]
    fn softening_keeps_the_light_and_spreads_it() {
        let mut values = vec![0.0; 21 * 21];
        values[10 * 21 + 10] = 1.0;
        soften(&mut values, 21, 2);
        assert!((values.iter().sum::<f32>() - 1.0).abs() < 1e-4);
        assert!(values[8 * 21 + 8] > 0.03 && values[7 * 21 + 10] == 0.0);
        // A radius wider than the picture does not break it.
        soften(&mut [1.0, 2.0], 2, 5);
    }
}
