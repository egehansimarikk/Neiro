//! Artwork pixels: turning cover images into Slint images, blurred backdrops and colour samples
//! for theming.

use material_colors::color::Rgb;
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

/// The backdrop is this small and scaled up smoothly by the renderer: a wide blur for free.
const BACKDROP_SIDE: u32 = 48;
const BLUR_RADIUS: usize = 3;
const BLUR_PASSES: usize = 3;

/// Decoded RGBA artwork. Cheap to clone (reference-counted) and `Send`, so it can be handed to
/// a worker thread for colour extraction.
#[derive(Clone)]
pub struct Artwork {
    pixels: SharedPixelBuffer<Rgba8Pixel>,
    blurred: SharedPixelBuffer<Rgba8Pixel>,
}

impl Artwork {
    /// Also prepares the blurred copy, so call this off the UI thread.
    pub fn new(pixels: SharedPixelBuffer<Rgba8Pixel>) -> Self {
        let blurred = blur(&pixels);
        Self { pixels, blurred }
    }

    /// The small blurred copy. Must be called on the UI thread.
    pub fn to_backdrop(&self) -> Image {
        Image::from_rgba8(self.blurred.clone())
    }

    /// A Slint image sharing the same pixel storage. Must be called on the UI thread.
    pub fn to_image(&self) -> Image {
        Image::from_rgba8(self.pixels.clone())
    }

    /// Up to `max_side × max_side` opaque pixels, nearest-neighbour downsampled. Quantization cost
    /// grows with the pixel count, so callers should keep `max_side` small (≈ 64).
    pub fn theme_samples(&self, max_side: u32) -> Vec<Rgb> {
        let (width, height) = (self.pixels.width(), self.pixels.height());
        if width == 0 || height == 0 || max_side == 0 {
            return Vec::new();
        }
        let step = width.max(height).div_ceil(max_side).max(1);
        let data = self.pixels.as_slice();
        let mut samples = Vec::with_capacity(((width / step + 1) * (height / step + 1)) as usize);
        for y in (0..height).step_by(step as usize) {
            for x in (0..width).step_by(step as usize) {
                if let Some(p) = data.get((y * width + x) as usize)
                    && p.a >= 200
                {
                    samples.push(Rgb::new(p.r, p.g, p.b));
                }
            }
        }
        samples
    }
}

/// Average the picture down to [`BACKDROP_SIDE`] and box-blur it.
fn blur(source: &SharedPixelBuffer<Rgba8Pixel>) -> SharedPixelBuffer<Rgba8Pixel> {
    let (width, height) = (source.width() as usize, source.height() as usize);
    if width == 0 || height == 0 {
        return SharedPixelBuffer::new(0, 0);
    }
    let side = BACKDROP_SIDE as usize;
    let data = source.as_slice();
    // The source pixels behind one output coordinate: at least one.
    let span = |i: usize, len: usize| {
        let start = i * len / side;
        start..((i + 1) * len / side).max(start + 1)
    };
    let mut small: Vec<[u32; 3]> = Vec::with_capacity(side * side);
    for y in 0..side {
        for x in 0..side {
            let mut sum = [0u32; 3];
            let mut count = 0;
            for row in span(y, height) {
                for p in &data[row * width..][span(x, width)] {
                    sum = [
                        sum[0] + u32::from(p.r),
                        sum[1] + u32::from(p.g),
                        sum[2] + u32::from(p.b),
                    ];
                    count += 1;
                }
            }
            small.push(sum.map(|s| s / count));
        }
    }
    let mut other = small.clone();
    for _ in 0..BLUR_PASSES {
        // Across the rows, then down the columns.
        for (step, line) in [(1, side), (side, 1)] {
            for l in 0..side {
                for i in 0..side {
                    let mut sum = [0u32; 3];
                    for k in 0..=2 * BLUR_RADIUS {
                        // Past an edge the edge pixel repeats.
                        let at = (i + k).saturating_sub(BLUR_RADIUS).min(side - 1);
                        let p = small[l * line + at * step];
                        sum = [sum[0] + p[0], sum[1] + p[1], sum[2] + p[2]];
                    }
                    other[l * line + i * step] = sum.map(|s| s / (2 * BLUR_RADIUS as u32 + 1));
                }
            }
            std::mem::swap(&mut small, &mut other);
        }
    }
    let mut out = SharedPixelBuffer::new(BACKDROP_SIDE, BACKDROP_SIDE);
    for (pixel, [r, g, b]) in out.make_mut_slice().iter_mut().zip(small) {
        *pixel = Rgba8Pixel {
            r: r as u8,
            g: g as u8,
            b: b as u8,
            a: 255,
        };
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_backdrop_mixes_neighbouring_colours() {
        let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(96, 96);
        for (i, p) in buffer.make_mut_slice().iter_mut().enumerate() {
            let left = i % 96 < 48;
            *p = Rgba8Pixel {
                r: if left { 200 } else { 0 },
                g: 90,
                b: if left { 0 } else { 200 },
                a: 255,
            };
        }
        let blurred = blur(&buffer);
        assert_eq!((blurred.width(), blurred.height()), (48, 48));
        let at = |x: usize| blurred.as_slice()[24 * 48 + x];
        assert_eq!((at(0).r, at(0).g, at(0).b), (200, 90, 0));
        assert_eq!((at(47).r, at(47).b), (0, 200));
        assert!(at(23).r > 40 && at(23).b > 40, "{:?}", at(23));
        assert_eq!(blur(&SharedPixelBuffer::new(0, 0)).width(), 0);
        // Smaller than the backdrop: stretched, not skipped.
        assert_eq!(blur(&SharedPixelBuffer::new(8, 8)).width(), 48);
    }

    #[test]
    fn samples_are_downsampled_and_skip_transparent_pixels() {
        let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(128, 128);
        for (i, p) in buffer.make_mut_slice().iter_mut().enumerate() {
            *p = Rgba8Pixel {
                r: 200,
                g: 40,
                b: 40,
                a: if i % 128 < 64 { 255 } else { 0 },
            };
        }
        let samples = Artwork::new(buffer).theme_samples(32);
        assert_eq!(samples.len(), 32 * 16);
        assert!(samples.iter().all(|c| *c == Rgb::new(200, 40, 40)));
    }
}
