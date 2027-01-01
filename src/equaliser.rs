//! The bands of the equaliser: what each does to the sound, and the curve
//! they make together.
//!
//! There are two kinds of equaliser, of which one is on: ten bands with fixed
//! places (`EQ_BANDS`), and bands that can be put anywhere, as wide as is
//! liked. The second is what headphone profiles are made of (see `autoeq`).

use serde::{Deserialize, Serialize};

use crate::player::{EQ_BANDS, Effects, band_runs};

/// How wide the ten fixed bands are, as a Q: about an octave.
pub const FIXED_Q: f32 = 1.41;
/// What a band can be set to: hertz, decibels, and Q.
pub const HZ: (f32, f32) = (20., 20_000.);
pub const GAIN: (f32, f32) = (-20., 20.);
pub const Q: (f32, f32) = (0.1, 10.);
/// The most bands that are run.
pub const MOST: usize = 40;
/// The same with the bass and the treble.
pub(crate) const MOST_FILTERS: usize = MOST + 2;

/// What a band raises or cuts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Shape {
    /// What lies around its frequency.
    #[default]
    Peak,
    /// Everything below it.
    LowShelf,
    /// Everything above it.
    HighShelf,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Band {
    pub shape: Shape,
    pub hz: f32,
    pub gain: f32,
    /// How narrow it is. A shelf's says how steep its step is.
    pub q: f32,
}

impl Default for Band {
    fn default() -> Self {
        Self { shape: Shape::Peak, hz: 1000., gain: 0., q: 1. }
    }
}

impl Band {
    pub fn peak(hz: f32, gain: f32, q: f32) -> Self {
        Self { shape: Shape::Peak, hz, gain, q }
    }

    /// With what is out of range brought into it. What is no number is as in
    /// a new band.
    pub fn tidied(self) -> Self {
        let new = Self::default();
        let tidy = |value: f32, (least, most): (f32, f32), new: f32| {
            if value.is_nan() { new } else { value.clamp(least, most) }
        };
        Self {
            shape: self.shape,
            hz: tidy(self.hz, HZ, new.hz),
            gain: tidy(self.gain, GAIN, new.gain),
            q: tidy(self.q, Q, new.q),
        }
    }
}

impl Effects {
    /// The bands of the equaliser that is chosen, whether it is on or not.
    pub fn bands(&self) -> Vec<Band> {
        self.each_band().collect()
    }

    /// Those that change a song of this rate, each with its place among all.
    /// None when the equaliser is off.
    pub fn running(&self, rate: Option<u32>) -> Vec<(usize, Band)> {
        self.each_running(rate).collect()
    }

    fn each_band(&self) -> impl Iterator<Item = Band> {
        let (fixed, free) = if self.parametric { (0, MOST) } else { (EQ_BANDS.len(), 0) };
        let fixed = EQ_BANDS.iter().zip(self.eq).take(fixed).map(|(&hz, gain)| Band::peak(hz, gain, FIXED_Q));
        fixed.chain(self.bands.iter().take(free).copied())
    }

    /// What `running` lists, for the audio thread, which may not ask for room for a list.
    pub(crate) fn each_running(&self, rate: Option<u32>) -> impl Iterator<Item = (usize, Band)> {
        let bands = self.each_band().enumerate().take(if self.eq_on { MOST } else { 0 });
        bands.filter(move |(_, band)| band_runs(band.hz, band.gain, rate))
    }

    /// The bass and the treble, as bands beside those of the equaliser. They
    /// work whether it is on or not.
    pub fn tone(&self) -> [Band; 2] {
        let shelf = |shape: Shape, hz: f32, gain: f32| Band { shape, hz, gain, q: 0.7 };
        [shelf(Shape::LowShelf, 100., self.bass), shelf(Shape::HighShelf, 10_000., self.treble)]
    }

    /// All that is run on a song of this rate: the equaliser's bands, and the
    /// tone with places of its own.
    pub(crate) fn each_filter(&self, rate: u32) -> impl Iterator<Item = (usize, Band)> {
        let tone = (MOST..).zip(self.tone()).filter(move |(_, band)| band_runs(band.hz, band.gain, Some(rate)));
        self.each_running(Some(rate)).chain(tone)
    }

    /// The most that the equaliser, where it is on, and the tone together raise
    /// anything, in decibels: what the pre-amp has to take away for nothing to
    /// get louder than it was.
    pub fn raises(&self) -> f32 {
        let mut bands = if self.eq_on { self.bands() } else { Vec::new() };
        bands.extend(self.tone());
        loudest(&bands)
    }
}

/// What a band is to the arithmetic: a filter of the second order, after
/// Robert Bristow-Johnson's cookbook. In 64 bits, as a low band at a high
/// sample rate is told from its neighbours by the last digits.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Biquad {
    b: [f64; 3],
    a: [f64; 2],
    z: [f64; 2],
}

impl Biquad {
    pub(crate) fn new(band: Band, rate: f32) -> Self {
        let Band { shape, hz, gain, q } = band;
        let amount = 10f64.powf(f64::from(gain) / 40.);
        let (sin, cos) = (std::f64::consts::TAU * f64::from(hz) / f64::from(rate)).sin_cos();
        let alpha = sin / (2. * f64::from(q));
        let (up, down) = (amount + 1., amount - 1.);
        let slope = 2. * amount.sqrt() * alpha;
        let (b, a) = match shape {
            Shape::Peak => (
                [1. + alpha * amount, -2. * cos, 1. - alpha * amount],
                [1. + alpha / amount, -2. * cos, 1. - alpha / amount],
            ),
            Shape::LowShelf => (
                [
                    amount * (up - down * cos + slope),
                    2. * amount * (down - up * cos),
                    amount * (up - down * cos - slope),
                ],
                [up + down * cos + slope, -2. * (down + up * cos), up + down * cos - slope],
            ),
            Shape::HighShelf => (
                [
                    amount * (up + down * cos + slope),
                    -2. * amount * (down + up * cos),
                    amount * (up + down * cos - slope),
                ],
                [up - down * cos + slope, 2. * (down - up * cos), up - down * cos - slope],
            ),
        };
        Self { b: b.map(|part| part / a[0]), a: [a[1] / a[0], a[2] / a[0]], z: [0.; 2] }
    }

    /// Go on from where `before` was, so that a band which is moved while a
    /// song plays does not click.
    pub(crate) fn after(self, before: &Self) -> Self {
        Self { z: before.z, ..self }
    }

    /// Start afresh, as after a jump to another place in the song.
    pub(crate) fn forget(&mut self) {
        self.z = [0.; 2];
    }

    pub(crate) fn run(&mut self, x: f64) -> f64 {
        // In silence what is kept gets smaller for ever, and numbers next to
        // nothing are slow to work with. And what is no number would stay for
        // the rest of the song.
        let kept = |z: f64| if z.is_finite() && z.abs() >= 1e-30 { z } else { 0. };
        let y = self.b[0] * x + self.z[0];
        self.z[0] = kept(self.b[1] * x - self.a[0] * y + self.z[1]);
        self.z[1] = kept(self.b[2] * x - self.a[1] * y);
        y
    }

    /// How much it raises `hz`, in decibels.
    fn raises(&self, hz: f32, rate: f32) -> f64 {
        let (sin, cos) = (std::f64::consts::TAU * f64::from(hz) / f64::from(rate)).sin_cos();
        // The filter at a point on the unit circle, as a real and an
        // imaginary part: z⁻¹ is (cos, -sin), and z⁻² that times itself.
        let (cos2, sin2) = (cos * cos - sin * sin, 2. * sin * cos);
        let square = |[zero, one, two]: [f64; 3]| {
            let (real, imaginary) = (zero + one * cos + two * cos2, one * sin + two * sin2);
            real * real + imaginary * imaginary
        };
        10. * (square(self.b) / square([1., self.a[0], self.a[1]])).log10()
    }
}

/// The rate a curve is worked out at, which is that of most outputs.
const DRAWN_AT: f32 = 48_000.;

/// How much these bands together raise each of `at`, hertz, in decibels.
pub fn curve(bands: &[Band], at: &[f32]) -> Vec<f32> {
    let filters: Vec<Biquad> = bands
        .iter()
        .filter(|band| band_runs(band.hz, band.gain, Some(DRAWN_AT as u32)))
        .map(|band| Biquad::new(*band, DRAWN_AT))
        .collect();
    at.iter().map(|&hz| filters.iter().map(|filter| filter.raises(hz, DRAWN_AT)).sum::<f64>() as f32).collect()
}

/// `count` frequencies over all that is heard, as far apart as they sound.
pub fn spread(count: usize) -> Vec<f32> {
    let (least, most) = HZ;
    let steps = count.saturating_sub(1).max(1) as f32;
    (0..count).map(|n| least * (most / least).powf(n as f32 / steps)).collect()
}

/// The most that these bands raise anything, in decibels: with a pre-amp that
/// takes it away again nothing gets louder than it was.
pub fn loudest(bands: &[Band]) -> f32 {
    let mut at = spread(240);
    at.extend(bands.iter().map(|band| band.hz));
    curve(bands, &at).into_iter().fold(0., f32::max)
}

/// Bands that come close to a curve given as points: hertz, in rising order,
/// and decibels. A third of an octave apart, which is as fine as is heard.
pub fn fitted(points: &[(f32, f32)]) -> Vec<Band> {
    const COUNT: usize = 31;
    /// Wider than what lies between two of them. As narrow as that, the
    /// curve would fall between them like a rope between posts.
    const WIDE: f32 = 2.4;
    if points.is_empty() {
        return Vec::new();
    }
    let places = spread(COUNT);
    let wanted: Vec<f32> = places.iter().map(|&hz| on_the_way(points, hz)).collect();
    let mut bands: Vec<Band> = places.iter().zip(&wanted).map(|(&hz, &gain)| Band::peak(hz, gain, WIDE)).collect();
    // Each band also raises what is beside it. What is too much is taken
    // back, a little better each time.
    for _ in 0..60 {
        let now = curve(&bands, &places);
        for ((band, now), wanted) in bands.iter_mut().zip(now).zip(&wanted) {
            band.gain = (band.gain + (wanted - now) * 0.6).clamp(GAIN.0, GAIN.1);
        }
    }
    bands.retain(|band| band_runs(band.hz, band.gain, None));
    bands
}

/// What the line through `points` is at `hz`. It goes on level at its ends.
fn on_the_way(points: &[(f32, f32)], hz: f32) -> f32 {
    let after = points.partition_point(|(at, _)| *at < hz);
    let (Some(&from), Some(&to)) = (points.get(after.wrapping_sub(1)), points.get(after)) else {
        let end = if after == 0 { points.first() } else { points.last() };
        return end.map_or(0., |(_, gain)| *gain);
    };
    let part = (hz / from.0).ln() / (to.0 / from.0).ln();
    from.1 + (to.1 - from.1) * part
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(bands: &[Band], hz: f32) -> f32 {
        curve(bands, &[hz])[0]
    }

    fn near(a: f32, b: f32, by: f32) {
        assert!((a - b).abs() < by, "{a} is not {b}");
    }

    #[test]
    fn each_shape_raises_what_it_is_for() {
        let peak = [Band::peak(1000., 6., 1.41)];
        near(at(&peak, 1000.), 6., 0.01);
        near(at(&peak, 60.), 0., 0.1);
        let low = [Band { shape: Shape::LowShelf, hz: 105., gain: 6., q: 0.7 }];
        near(at(&low, 20.), 6., 0.15);
        near(at(&low, 105.), 3., 0.01);
        near(at(&low, 5000.), 0., 0.01);
        let high = [Band { shape: Shape::HighShelf, hz: 8000., gain: -4., q: 0.7 }];
        near(at(&high, 20.), 0., 0.01);
        near(at(&high, 8000.), -2., 0.01);
        near(at(&high, 20_000.), -4., 0.1);
    }

    /// What the curve says is what a tone run through the filter comes to.
    #[test]
    fn a_filter_does_what_its_curve_says() {
        for band in [
            Band::peak(300., -7., 0.6),
            Band { shape: Shape::LowShelf, hz: 200., gain: 5., q: 0.9 },
            Band { shape: Shape::HighShelf, hz: 2500., gain: 8., q: 0.5 },
        ] {
            for hz in [50., 300., 2000., 9000.] {
                let mut filter = Biquad::new(band, DRAWN_AT);
                let tone = |n: usize| (std::f64::consts::TAU * f64::from(hz) * n as f64 / f64::from(DRAWN_AT)).sin();
                let out: Vec<f64> = (0..48_000).map(|n| filter.run(tone(n))).collect();
                // A sine's power is half the square of its height.
                let power = out[24_000..].iter().map(|x| x * x).sum::<f64>() / 24_000.;
                near((10. * (power * 2.).log10()) as f32, at(&[band], hz), 0.05);
            }
        }
    }

    #[test]
    fn a_band_that_is_moved_goes_on_from_where_it_was() {
        let (from, to) = (Band::peak(60., 6., 1.), Band::peak(60., 6.5, 1.));
        let tone = |n: usize| (std::f64::consts::TAU * 60. * n as f64 / 48_000.).sin();
        let step = |keeps: bool| {
            let mut filter = Biquad::new(from, 48_000.);
            let mut last = 0.;
            // Up to a quarter of a wave, where the sound is loudest.
            for n in 0..48_200 {
                last = filter.run(tone(n));
            }
            let next = Biquad::new(to, 48_000.);
            let mut next = if keeps { next.after(&filter) } else { next };
            (next.run(tone(48_200)) - last).abs()
        };
        assert!(step(true) < 0.01, "it jumped by {}", step(true));
        assert!(step(false) > 0.5, "without that it does");
    }

    #[test]
    fn silence_becomes_nothing_at_all() {
        let mut filter = Biquad::new(Band::peak(31., 12., 1.41), 48_000.);
        filter.run(1.);
        for _ in 0..400_000 {
            filter.run(0.);
        }
        assert_eq!(filter.z, [0.; 2]);
    }

    #[test]
    fn a_sample_that_is_no_number_does_not_stay() {
        let tone = |n: usize| (std::f64::consts::TAU * 440. * n as f64 / 48_000.).sin();
        for band in [Band::peak(31., 12., 1.41), Band { shape: Shape::HighShelf, hz: 8_000., gain: -6., q: 0.7 }] {
            for odd in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
                let (mut filter, mut whole) = (Biquad::new(band, 48_000.), Biquad::new(band, 48_000.));
                for n in 0..96_000 {
                    let wanted = whole.run(tone(n));
                    let got = filter.run(if n == 200 { odd } else { tone(n) });
                    assert!(n == 200 || got.is_finite(), "{odd}: {got} at {n}");
                    assert!(n < 90_000 || (got - wanted).abs() < 1e-3, "{odd}: {got}, not {wanted}");
                }
            }
        }
    }

    #[test]
    fn only_the_chosen_kind_runs() {
        let mut effects = Effects { eq_on: true, bands: vec![Band::peak(100., 3., 1.), Band::default()], ..Effects::default() };
        effects.eq[2] = 2.;
        assert_eq!(effects.running(None), [(2, Band::peak(125., 2., FIXED_Q))]);
        effects.parametric = true;
        assert_eq!(effects.running(None), [(0, Band::peak(100., 3., 1.))], "one at 0 dB does nothing");
        effects.eq_on = false;
        assert_eq!(effects.running(None), []);
    }

    #[test]
    fn the_tone_is_beside_the_equaliser_and_never_in_its_curve() {
        let plain = Effects { eq: [1.; 10], ..Effects::default() };
        let mut effects = Effects { bass: 6., treble: -4., ..plain.clone() };
        assert_eq!(effects.tone().map(|band| band.gain), [6., -4.]);
        near(at(&effects.tone(), 20.), 6., 0.15);
        near(at(&effects.tone(), 1000.), 0., 0.1);
        near(at(&effects.tone(), 20_000.), -4., 0.3);
        // What is drawn and saved of the equaliser is as it was.
        assert_eq!(effects.bands(), plain.bands());
        assert_eq!(effects.running(None), []);
        // The room it takes: its own with the equaliser off, and both with it on.
        near(effects.raises(), 6., 0.15);
        effects.eq_on = true;
        assert!(effects.raises() > 6.9, "{}", effects.raises());
        effects.bass = 0.;
        near(effects.raises(), loudest(&effects.bands()), 0.15);
        assert_eq!(Effects::default().raises(), 0.);
    }

    #[test]
    fn a_band_is_brought_into_range() {
        let wild = Band { shape: Shape::LowShelf, hz: 0., gain: f32::INFINITY, q: f32::NAN };
        assert_eq!(wild.tidied(), Band { shape: Shape::LowShelf, hz: 20., gain: 20., q: 1. });
    }

    #[test]
    fn the_loudest_place_is_found() {
        assert_eq!(loudest(&[Band::peak(1000., -6., 1.)]), 0.);
        near(loudest(&[Band::peak(1234., 6., 9.)]), 6., 0.01);
        assert!(loudest(&[Band::peak(1000., 6., 1.), Band::peak(1300., 6., 1.)]) > 9., "two beside each other add up");
    }

    #[test]
    fn a_curve_of_points_is_followed() {
        let points = [(20., -2.), (60., 5.), (200., 1.), (1000., 0.), (3000., -6.), (6000., 3.), (12_000., -1.), (20_000., -4.)];
        let bands = fitted(&points);
        assert!(bands.len() <= MOST);
        for hz in spread(100).into_iter().filter(|hz| (25.0..15_000.0).contains(hz)) {
            near(at(&bands, hz), on_the_way(&points, hz), 0.75);
        }
        assert_eq!(fitted(&[]), []);
    }
}
