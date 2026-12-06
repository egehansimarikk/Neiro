//! Material You theming: artwork → seed colour → Material 3 light/dark schemes → animated
//! transition of `MaterialPalette.schemes`.
//!
//! Quantization runs on a short-lived worker thread; only the final interpolation runs on the
//! UI thread (one struct assignment per frame for ~400 ms).

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use material_colors::{
    color::Rgb, dynamic_color::variant::Variant, image::extract_color, scheme::Scheme,
    theme::ThemeBuilder,
};
use slint::{Color, ComponentHandle, Timer, TimerMode};

use super::{AppWindow, MaterialPalette, MaterialScheme, MaterialSchemes};

/// Neiro's own seed colour, used when dynamic colour is off or no artwork is available.
pub const BRAND_SEED: Rgb = Rgb::new(0x6D, 0x5B, 0xD0);

pub const TRANSITION: Duration = Duration::from_millis(420);
const FRAME: Duration = Duration::from_millis(16);
const SAMPLE_SIDE: u32 = 64;

/// Calls `$m!` with every (Slint field, material-colors field) pair of a Material 3 scheme.
macro_rules! scheme_roles {
    ($m:ident) => {
        $m! {
            primary: primary, surfaceTint: surface_tint, onPrimary: on_primary,
            primaryContainer: primary_container, onPrimaryContainer: on_primary_container,
            secondary: secondary, onSecondary: on_secondary,
            secondaryContainer: secondary_container, onSecondaryContainer: on_secondary_container,
            tertiary: tertiary, onTertiary: on_tertiary,
            tertiaryContainer: tertiary_container, onTertiaryContainer: on_tertiary_container,
            error: error, onError: on_error,
            errorContainer: error_container, onErrorContainer: on_error_container,
            background: background, onBackground: on_background,
            surface: surface, onSurface: on_surface,
            surfaceVariant: surface_variant, onSurfaceVariant: on_surface_variant,
            outline: outline, outlineVariant: outline_variant,
            shadow: shadow, scrim: scrim,
            inverseSurface: inverse_surface, inverseOnSurface: inverse_on_surface,
            inversePrimary: inverse_primary,
            primaryFixed: primary_fixed, onPrimaryFixed: on_primary_fixed,
            primaryFixedDim: primary_fixed_dim, onPrimaryFixedVariant: on_primary_fixed_variant,
            secondaryFixed: secondary_fixed, onSecondaryFixed: on_secondary_fixed,
            secondaryFixedDim: secondary_fixed_dim, onSecondaryFixedVariant: on_secondary_fixed_variant,
            tertiaryFixed: tertiary_fixed, onTertiaryFixed: on_tertiary_fixed,
            tertiaryFixedDim: tertiary_fixed_dim, onTertiaryFixedVariant: on_tertiary_fixed_variant,
            surfaceDim: surface_dim, surfaceBright: surface_bright,
            surfaceContainerLowest: surface_container_lowest,
            surfaceContainerLow: surface_container_low,
            surfaceContainer: surface_container,
            surfaceContainerHigh: surface_container_high,
            surfaceContainerHighest: surface_container_highest,
        }
    };
}

fn to_color(c: Rgb) -> Color {
    Color::from_rgb_u8(c.red, c.green, c.blue)
}

fn convert_scheme(s: &Scheme) -> MaterialScheme {
    macro_rules! build {
        ($($slint:ident : $mc:ident),* $(,)?) => {
            MaterialScheme { $($slint: to_color(s.$mc),)* }
        };
    }
    scheme_roles!(build)
}

/// Both schemes for a seed colour. `Content` keeps the palette close to the artwork's hue.
pub fn schemes_from_seed(seed: Rgb) -> MaterialSchemes {
    let theme = ThemeBuilder::with_source(seed)
        .variant(Variant::Content)
        .build();
    MaterialSchemes {
        light: convert_scheme(&theme.schemes.light),
        dark: convert_scheme(&theme.schemes.dark),
    }
}

/// The best theme seed for a set of artwork pixels (Celebi quantizer + Material scorer).
pub fn seed_from_samples(samples: &[Rgb]) -> Rgb {
    if samples.is_empty() {
        BRAND_SEED
    } else {
        extract_color(samples)
    }
}

fn lerp_color(a: Color, b: Color, t: f32) -> Color {
    let (a, b) = (a.to_argb_u8(), b.to_argb_u8());
    let mix = |x: u8, y: u8| -> u8 {
        let v = f32::from(x) + (f32::from(y) - f32::from(x)) * t;
        v.round().clamp(0.0, 255.0) as u8
    };
    Color::from_argb_u8(
        mix(a.alpha, b.alpha),
        mix(a.red, b.red),
        mix(a.green, b.green),
        mix(a.blue, b.blue),
    )
}

fn lerp_scheme(a: &MaterialScheme, b: &MaterialScheme, t: f32) -> MaterialScheme {
    macro_rules! build {
        ($($slint:ident : $mc:ident),* $(,)?) => {
            MaterialScheme { $($slint: lerp_color(a.$slint, b.$slint, t),)* }
        };
    }
    scheme_roles!(build)
}

/// Interpolate both schemes; `t` is clamped to `0..=1`.
pub fn lerp_schemes(a: &MaterialSchemes, b: &MaterialSchemes, t: f32) -> MaterialSchemes {
    let t = t.clamp(0.0, 1.0);
    MaterialSchemes {
        light: lerp_scheme(&a.light, &b.light, t),
        dark: lerp_scheme(&a.dark, &b.dark, t),
    }
}

/// Material "emphasized decelerate"-like ease-out.
fn ease_out_cubic(t: f32) -> f32 {
    1.0 - (1.0 - t).powi(3)
}

thread_local! {
    /// The single transition timer. UI-thread only; restarting it replaces a running transition.
    static TRANSITION_TIMER: Timer = Timer::default();
}

/// Animate `MaterialPalette.schemes` from its current value to `target`.
fn start_transition(window: &AppWindow, target: MaterialSchemes) {
    let from = window.global::<MaterialPalette>().get_schemes();
    if from == target {
        return;
    }
    let weak = window.as_weak();
    let started = Instant::now();
    TRANSITION_TIMER.with(|timer| {
        timer.start(TimerMode::Repeated, FRAME, move || {
            let t = started.elapsed().as_secs_f32() / TRANSITION.as_secs_f32();
            let Some(window) = weak.upgrade() else {
                TRANSITION_TIMER.with(Timer::stop);
                return;
            };
            let palette = window.global::<MaterialPalette>();
            if t >= 1.0 {
                palette.set_schemes(target.clone());
                TRANSITION_TIMER.with(Timer::stop);
            } else {
                palette.set_schemes(lerp_schemes(&from, &target, ease_out_cubic(t)));
            }
        });
    });
}

/// Owns the request generation so that a slow extraction for a track the user already skipped
/// never overrides the theme of the newer one.
pub struct ThemeEngine {
    window: slint::Weak<AppWindow>,
    generation: Arc<AtomicU64>,
}

impl ThemeEngine {
    pub fn new(window: &AppWindow) -> Self {
        Self {
            window: window.as_weak(),
            generation: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Set the brand scheme immediately (startup).
    pub fn set_brand_now(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        if let Some(window) = self.window.upgrade() {
            window
                .global::<MaterialPalette>()
                .set_schemes(schemes_from_seed(BRAND_SEED));
        }
    }

    /// Fade back to the brand scheme (dynamic colour turned off).
    pub fn transition_to_brand(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        if let Some(window) = self.window.upgrade() {
            start_transition(&window, schemes_from_seed(BRAND_SEED));
        }
    }

    /// Extract a scheme from artwork on a worker thread, then fade to it on the UI thread.
    pub fn transition_to_artwork(&self, artwork: super::artwork::Artwork) {
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let latest = Arc::clone(&self.generation);
        let window = self.window.clone();
        let spawned = std::thread::Builder::new()
            .name("neiro-theme".into())
            .spawn(move || {
                let seed = seed_from_samples(&artwork.theme_samples(SAMPLE_SIDE));
                let schemes = schemes_from_seed(seed);
                tracing::debug!(seed = %seed.as_hex(), "artwork theme ready");
                let posted = window.upgrade_in_event_loop(move |window| {
                    if latest.load(Ordering::SeqCst) == generation {
                        start_transition(&window, schemes);
                    }
                });
                if let Err(err) = posted {
                    tracing::debug!(%err, "event loop gone before theme was applied");
                }
            });
        if let Err(err) = spawned {
            tracing::warn!(%err, "could not start theme worker");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn red_artwork_gives_a_reddish_primary() {
        let samples = vec![Rgb::new(210, 30, 40); 400];
        let seed = seed_from_samples(&samples);
        let schemes = schemes_from_seed(seed);
        let p = schemes.light.primary.to_argb_u8();
        assert!(p.red > p.blue && p.red > p.green, "primary {p:?}");
        // Dark scheme surfaces are dark, light scheme surfaces are light.
        assert!(schemes.dark.surface.to_argb_u8().red < 60);
        assert!(schemes.light.surface.to_argb_u8().red > 200);
    }

    #[test]
    fn empty_samples_fall_back_to_brand() {
        assert_eq!(seed_from_samples(&[]), BRAND_SEED);
    }

    #[test]
    fn interpolation_hits_both_endpoints() {
        let a = schemes_from_seed(Rgb::new(200, 30, 30));
        let b = schemes_from_seed(Rgb::new(30, 60, 200));
        assert_eq!(lerp_schemes(&a, &b, 0.0), a);
        assert_eq!(lerp_schemes(&a, &b, 1.0), b);
        assert_eq!(lerp_schemes(&a, &b, 7.0), b);
        let mid = lerp_schemes(&a, &b, 0.5).light.primary.to_argb_u8();
        let (pa, pb) = (a.light.primary.to_argb_u8(), b.light.primary.to_argb_u8());
        assert!(mid.blue >= pa.blue.min(pb.blue) && mid.blue <= pa.blue.max(pb.blue));
    }

    #[test]
    fn easing_is_monotonic_and_bounded() {
        assert_eq!(ease_out_cubic(0.0), 0.0);
        assert_eq!(ease_out_cubic(1.0), 1.0);
        assert!(ease_out_cubic(0.5) > 0.5);
    }
}
