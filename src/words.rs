//! Counts put into words, for the lines under a heading.

/// A whole number with commas between thousands.
pub fn thousands(n: usize) -> String {
    let text = n.to_string();
    let mut digits = String::new();
    for (i, ch) in text.chars().enumerate() {
        if i > 0 && (text.len() - i) % 3 == 0 {
            digits.push(',');
        }
        digits.push(ch);
    }
    digits
}

/// A key by how far it is from a song's own: "Normal", "+1 semitone",
/// "−2.5 semitones".
pub fn semitones(key: f32) -> String {
    let (sign, many) = (if key < 0. { "−" } else { "+" }, key.abs());
    match many {
        0. => "Normal".into(),
        1. => format!("{sign}1 semitone"),
        _ => format!("{sign}{many} semitones"),
    }
}

/// `n` of `noun`: "1 track", "2,000 tracks".
pub fn plural(n: usize, noun: &str) -> String {
    let digits = thousands(n);
    if n == 1 { format!("{digits} {noun}") } else { format!("{digits} {noun}s") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_told_by_how_far_it_is_moved() {
        let told = [0., 1., -1., 2., -2.5, 0.5].map(semitones);
        assert_eq!(told, ["Normal", "+1 semitone", "−1 semitone", "+2 semitones", "−2.5 semitones", "+0.5 semitones"]);
    }
}
