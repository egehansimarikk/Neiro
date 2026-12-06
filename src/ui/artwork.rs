//! Artwork pixels: turning cover images into Slint images and into colour samples for theming.

use material_colors::color::Rgb;
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

/// Decoded RGBA artwork. Cheap to clone (reference-counted) and `Send`, so it can be handed to
/// a worker thread for colour extraction.
#[derive(Clone)]
pub struct Artwork {
    pixels: SharedPixelBuffer<Rgba8Pixel>,
}

impl Artwork {
    pub fn new(pixels: SharedPixelBuffer<Rgba8Pixel>) -> Self {
        Self { pixels }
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

#[cfg(test)]
mod tests {
    use super::*;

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
