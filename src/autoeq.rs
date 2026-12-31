//! Equaliser profiles for headphones: files made for Equalizer APO, which
//! many programs write, and the collection of the AutoEq project
//! (<https://github.com/jaakkopasanen/AutoEq>, by Jaakko Pasanen, MIT), which
//! has thousands of headphones after the measurements of others.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};

use crate::equaliser::{Band, GAIN, MOST, Shape, fitted, loudest};

/// What a profile sets the equaliser to.
#[derive(Clone, Debug, PartialEq)]
pub struct Profile {
    pub preamp: f32,
    pub bands: Vec<Band>,
}

/// Read a profile: lines such as `Filter 1: ON PK Fc 105 Hz Gain 5.5 dB
/// Q 0.70`, or one that begins with `GraphicEQ:`. A file with no pre-amp of
/// its own gets one under which nothing becomes louder than it was. `None`
/// when there is no band in it.
pub fn read(text: &str) -> Option<Profile> {
    let (mut preamp, mut bands, mut points) = (None, Vec::new(), Vec::new());
    for line in text.lines() {
        let line = line.trim().trim_start_matches('\u{feff}');
        let Some((name, rest)) = line.split_once(':') else { continue };
        let name = name.trim().to_ascii_lowercase();
        if name == "preamp" {
            preamp = rest.split_whitespace().next().and_then(number).or(preamp);
        } else if name == "graphiceq" {
            points.extend(rest.split(';').filter_map(point));
        } else if name.split_whitespace().next() == Some("filter") {
            bands.extend(band(rest));
        }
    }
    if bands.is_empty() && !points.is_empty() {
        points.sort_by(|a: &(f32, f32), b| a.0.total_cmp(&b.0));
        // The pre-amp is in the points. What they have in common is taken
        // out, so that the bands make nothing but the shape.
        let common = points.iter().map(|(_, gain)| gain).sum::<f32>() / points.len() as f32;
        points.iter_mut().for_each(|(_, gain)| *gain -= common);
        bands = fitted(&points);
        preamp = Some(preamp.unwrap_or(0.) + (common * 10.).round() / 10.);
    }
    bands.truncate(MOST);
    if bands.is_empty() {
        return None;
    }
    let preamp = preamp.unwrap_or_else(|| (-loudest(&bands) * 10.).floor() / 10.);
    Some(Profile { preamp: preamp.clamp(GAIN.0, GAIN.1), bands })
}

fn number(word: &str) -> Option<f32> {
    word.parse().ok().filter(|number: &f32| number.is_finite())
}

/// "20 -4.1": hertz and decibels.
fn point(pair: &str) -> Option<(f32, f32)> {
    let mut words = pair.split_whitespace().map(number);
    let (hz, gain) = (words.next()??, words.next()??);
    (hz > 0.).then_some((hz, gain))
}

/// "ON PK Fc 105 Hz Gain 5.5 dB Q 0.70". `None` for one that is off, and for
/// a kind that is not known here.
fn band(line: &str) -> Option<Band> {
    let words: Vec<String> = line.split_whitespace().map(str::to_ascii_lowercase).collect();
    if words.first()? != "on" {
        return None;
    }
    let shape = match words.get(1)?.as_str() {
        "pk" | "peq" | "modal" => Shape::Peak,
        "ls" | "lsc" | "lsq" => Shape::LowShelf,
        "hs" | "hsc" | "hsq" => Shape::HighShelf,
        _ => return None,
    };
    let after = |name: &str| {
        let at = words.iter().position(|word| word == name)?;
        number(words.get(at + 1)?)
    };
    // A shelf without one is as steep as can be without a bump.
    let q = after("q").unwrap_or(std::f32::consts::FRAC_1_SQRT_2);
    Some(Band { shape, hz: after("fc")?, gain: after("gain")?, q }.tidied())
}

const RESULTS: &str = "https://raw.githubusercontent.com/jaakkopasanen/AutoEq/master/results";
/// The index as it was fetched last, and how long that will do.
const KEPT: &str = "autoeq-index.md";
const FRESH: Duration = Duration::from_secs(14 * 24 * 60 * 60);

/// Headphones in AutoEq's collection.
#[derive(Clone, Debug, PartialEq)]
pub struct Headphones {
    pub name: String,
    /// Who measured them, and on what: "crinacle on 711".
    pub by: String,
    /// Its folder in the collection, as it stands in an address.
    path: String,
}

/// All of the collection, the better measurements of the same headphones
/// first. Fetched every other week, and kept in between. Blocking.
pub fn headphones() -> Result<Vec<Headphones>> {
    let kept = crate::config::cache_dir()?.join(KEPT);
    if let Some(all) = fresh(&kept) {
        return Ok(all);
    }
    match fetch(&format!("{RESULTS}/INDEX.md")) {
        Ok(text) => {
            let all = listed(&text);
            anyhow::ensure!(!all.is_empty(), "AutoEq's list could not be read");
            if let Err(err) = crate::sources::write_atomically(&kept, text.as_bytes()) {
                log::warn!("keeping AutoEq's list: {err:#}");
            }
            Ok(all)
        }
        // An old one is better than none.
        Err(err) => match std::fs::read_to_string(&kept).map(|text| listed(&text)) {
            Ok(all) if !all.is_empty() => Ok(all),
            _ => Err(err),
        },
    }
}

fn fresh(kept: &Path) -> Option<Vec<Headphones>> {
    let age = std::fs::metadata(kept).ok()?.modified().ok()?.elapsed().ok()?;
    let all = (age < FRESH).then(|| std::fs::read_to_string(kept).ok())??;
    Some(listed(&all)).filter(|all| !all.is_empty())
}

fn fetch(url: &str) -> Result<String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(30)))
        .user_agent(crate::program::user_agent())
        .build()
        .into();
    let mut reply = agent.get(url).call().context("asking for AutoEq's profiles")?;
    reply.body_mut().read_to_string().context("reading AutoEq's profiles")
}

/// The lines of its index: `- [Name](./source/kind/Name) by Someone on a rig`.
fn listed(index: &str) -> Vec<Headphones> {
    let one = |line: &str| {
        // A name can have brackets, and so the address. The last of each
        // before " by " ends them.
        let (linked, by) = line.strip_prefix("- [")?.rsplit_once(") by ")?;
        let (name, path) = linked.split_once("](./")?;
        let safe = !path.split('/').any(|part| part.is_empty() || part == "..") && path.bytes().all(|b| b.is_ascii_graphic());
        safe.then(|| Headphones { name: name.into(), by: by.trim().into(), path: path.into() })
    };
    index.lines().filter_map(one).collect()
}

/// Letters and digits only, for names that are written in many ways.
fn bare(text: &str) -> String {
    text.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// Whether `word`, bare, begins where a word of `name` does: "hd600" in
/// "Sennheiser HD 600", but not in "Denon AH-D600".
fn begins(name: &str, word: &str) -> bool {
    let parts: Vec<String> = name.split(|c: char| !c.is_alphanumeric()).map(bare).collect();
    (0..parts.len()).any(|n| parts[n..].concat().starts_with(word))
}

/// Which of them `said` can mean, the likeliest first and `most` at most.
pub fn find(all: &[Headphones], said: &str, most: usize) -> Vec<usize> {
    let words: Vec<String> = said.split_whitespace().map(bare).filter(|word| !word.is_empty()).collect();
    if words.is_empty() {
        return Vec::new();
    }
    let whole = words.concat();
    let mut found: Vec<(bool, bool, usize, usize)> = all
        .iter()
        .enumerate()
        .filter_map(|(n, one)| {
            let name = bare(&one.name);
            let there = words.iter().all(|word| name.contains(word.as_str()));
            // Those with the words as words come first, then one that is all
            // but what was said before one with more to it. Those of the same
            // name stay in AutoEq's order.
            there.then(|| {
                let apart = words.iter().any(|word| !begins(&one.name, word));
                (apart, !name.contains(&whole), name.len(), n)
            })
        })
        .collect();
    found.sort_by(|a, b| (a.0, a.1, a.2, &all[a.3].name, a.3).cmp(&(b.0, b.1, b.2, &all[b.3].name, b.3)));
    found.into_iter().take(most).map(|(.., n)| n).collect()
}

/// The profile of these headphones. Blocking.
pub fn profile(of: &Headphones) -> Result<Profile> {
    let name = of.path.rsplit('/').next().unwrap_or_default();
    let text = fetch(&format!("{RESULTS}/{}/{name}%20ParametricEQ.txt", of.path))?;
    read(&text).ok_or_else(|| anyhow!("the profile of {} could not be read", of.name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::equaliser::curve;

    #[test]
    fn a_parametric_profile_is_read() {
        let text = "Preamp: -6.9 dB\r\nFilter 1: ON LSC Fc 105 Hz Gain 5.5 dB Q 0.70\r\n\
                    Filter 2: ON PK Fc 3071 Hz Gain -0.0 dB Q 2.12\nFilter 3: OFF PK Fc 50 Hz Gain 9 dB Q 1\n\
                    Filter 4: ON HSC Fc 10000 Hz Gain -2.4 dB Q 0.70\nFilter 5: ON NO Fc 60 Hz\nfilter: on hs fc 9000 hz gain 1 db\n";
        let Profile { preamp, bands } = read(text).unwrap();
        assert_eq!(preamp, -6.9);
        assert_eq!(bands.len(), 4);
        assert_eq!(bands[0], Band { shape: Shape::LowShelf, hz: 105., gain: 5.5, q: 0.7 });
        assert_eq!(bands[1], Band::peak(3071., -0., 2.12));
        assert_eq!(bands[2].shape, Shape::HighShelf);
        assert_eq!((bands[3].hz, bands[3].gain), (9000., 1.));
        assert!((bands[3].q - 0.707).abs() < 0.001);
    }

    #[test]
    fn a_profile_without_a_pre_amp_gets_one() {
        let made = read("Filter 1: ON PK Fc 1000 Hz Gain 6 dB Q 1").unwrap();
        assert!((-6.2..=-6.).contains(&made.preamp), "{}", made.preamp);
    }

    #[test]
    fn a_curve_of_points_keeps_its_loudness() {
        let made = read("GraphicEQ: 20 -4.0; 100 -1.0; 1000 -6.0; 3000 -9.0; 10000 -5.0; 19871 -5.0").unwrap();
        for (hz, wanted) in [(100., -1.), (1000., -6.), (3000., -9.), (10_000., -5.)] {
            let is = made.preamp + curve(&made.bands, &[hz])[0];
            assert!((is - wanted).abs() < 0.8, "{hz} Hz is at {is}");
        }
    }

    #[test]
    fn what_is_no_profile_is_none() {
        for text in ["", "Preamp: -3 dB", "{\"name\": 1}", "GraphicEQ: x y; 0 1", "Filter 1: ON PK Fc x Hz Gain 1 dB Q 1"] {
            assert_eq!(read(text), None, "{text}");
        }
    }

    const INDEX: &str = "# Index\nThis is a list\n\n\
        - [1MORE Aero (ANC Off)](./HypetheSonics/GRAS%20RA0045%20in-ear/1MORE%20Aero%20(ANC%20Off)) by HypetheSonics on GRAS RA0045\n\
        - [Moondrop Chu](./oratory1990/in-ear/Moondrop%20Chu) by oratory1990\n\
        - [Moondrop Chu](./crinacle/711%20in-ear/Moondrop%20Chu) by crinacle on 711\n\
        - [Moondrop Chu 2](./crinacle/711%20in-ear/Moondrop%20Chu%202) by crinacle on 711\n\
        - [Sony WH-1000XM4](./oratory1990/over-ear/Sony%20WH-1000XM4) by oratory1990\n\
        - [Bad](./../../x) by Someone\n";

    #[test]
    fn the_index_is_read() {
        let all = listed(INDEX);
        assert_eq!(all.len(), 5, "one that leads elsewhere is left out");
        assert_eq!(all[0].name, "1MORE Aero (ANC Off)");
        assert_eq!(all[0].path, "HypetheSonics/GRAS%20RA0045%20in-ear/1MORE%20Aero%20(ANC%20Off)");
        assert_eq!(all[0].by, "HypetheSonics on GRAS RA0045");
    }

    #[test]
    fn headphones_are_found_however_they_are_written() {
        let all = listed(INDEX);
        assert_eq!(find(&all, "chu moondrop", 9), [1, 2, 3], "the better measurement first, then the longer name");
        assert_eq!(find(&all, "wh1000xm4", 9), [4]);
        assert_eq!(find(&all, "Sony WH 1000", 9), [4]);
        assert_eq!(find(&all, "moondrop chu", 1), [1]);
        assert!(find(&all, " - ", 9).is_empty());
        assert!(find(&all, "sennheiser", 9).is_empty());
    }

    #[test]
    fn a_word_in_the_middle_of_another_comes_last() {
        let named = |name: &str| Headphones { name: name.into(), by: String::new(), path: "x".into() };
        let all = ["Denon AH-D600", "Sennheiser HD 600 Anniversary", "Sennheiser HD 600"].map(named);
        for said in ["hd 600", "hd600", "HD-600"] {
            assert_eq!(find(&all, said, 9), [2, 1, 0], "{said}");
        }
        assert_eq!(find(&all, "d600", 1), [0]);
    }

    /// Asks GitHub: `cargo test -- --ignored the_collection_is_there`.
    #[test]
    #[ignore = "goes online"]
    fn the_collection_is_there() {
        let all = listed(&fetch(&format!("{RESULTS}/INDEX.md")).unwrap());
        assert!(all.len() > 8000, "{}", all.len());
        for said in ["sennheiser hd 600", "moondrop chu", "1more aero anc off"] {
            let one = &all[find(&all, said, 1)[0]];
            let made = profile(one).unwrap();
            println!("{} by {}: {} dB, {} bands", one.name, one.by, made.preamp, made.bands.len());
            assert_eq!(made.bands.len(), 10);
        }
    }
}
