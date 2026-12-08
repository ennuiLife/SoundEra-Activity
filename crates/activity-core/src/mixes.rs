//! Picking songs for mixes: what a person's listening weighs, and what the others' listening suggests to someone.


use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

/// One song of a person's listening, as the app sends it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Heard {
    pub song: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub plays: u32,
    #[serde(default)]
    pub starred: bool,
}

pub const MAX_HEARD: usize = 20_000;
const MAX_ID: usize = 128;

/// What a song counts for: a star, and plays that matter less the more there already are.
pub fn weight(h: &Heard) -> f64 {
    (if h.starred { 3.0 } else { 0.0 }) + (1.0 + h.plays as f64).log2()
}

/// Starred, or played more than once.
pub fn likes(h: &Heard) -> bool {
    h.starred || h.plays >= 2
}

pub fn validate(list: &[Heard]) -> Result<(), &'static str> {
    if list.len() > MAX_HEARD {
        return Err("too many songs");
    }
    let fine = |id: &str| id.chars().count() <= MAX_ID && !id.chars().any(char::is_control);
    if list.iter().any(|h| h.song.is_empty() || !fine(&h.song) || !fine(&h.artist)) {
        return Err("bad id");
    }
    Ok(())
}

/// Up to `n` songs the others like that are not in `mine` or `recent`. Songs more people like come first;
/// among those, a draw that leans on how much they are listened to.
pub fn others_picks<R: rand::Rng>(mine: &[Heard], others: &[Vec<Heard>], recent: &[String], n: usize, rng: &mut R) -> Vec<String> {
    let known: HashSet<&str> = mine.iter().map(|h| h.song.as_str()).chain(recent.iter().map(String::as_str)).collect();
    // A BTreeMap, so a seeded draw gives the same songs every time.
    let mut liked: BTreeMap<&str, (usize, f64)> = BTreeMap::new();
    for person in others {
        let mut seen = HashSet::new();
        for h in person.iter().filter(|h| likes(h) && !known.contains(h.song.as_str())) {
            if seen.insert(h.song.as_str()) {
                let e = liked.entry(&h.song).or_default();
                e.0 += 1;
                e.1 += weight(h);
            }
        }
    }
    let mut drawn: Vec<(usize, f64, &str)> = liked.into_iter().map(|(song, (people, w))| (people, rng.gen_range(f64::EPSILON..1.0f64).powf(1.0 / w), song)).collect();
    drawn.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.total_cmp(&a.1)));
    drawn.into_iter().take(n).map(|d| d.2.to_string()).collect()
}

/// Days since 1970-01-01 of a real `YYYY-MM-DD`.
fn day_number(date: &str) -> Option<i64> {
    let b = date.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' || !b.iter().enumerate().all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit()) {
        return None;
    }
    let (y, m, d): (i64, i64, i64) = (date[..4].parse().ok()?, date[5..7].parse().ok()?, date[8..].parse().ok()?);
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let long = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => 28 + i64::from(leap),
        _ => return None,
    };
    if d < 1 || d > long {
        return None;
    }
    // Howard Hinnant's days_from_civil: years start in March.
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

/// A date is the asker's own, so it may be a day before or after the service's.
pub fn day_ok(date: &str, now_ms: u64) -> bool {
    day_number(date).is_some_and(|d| (d - (now_ms / 86_400_000) as i64).abs() <= 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{rngs::StdRng, SeedableRng};

    fn h(song: &str, plays: u32, starred: bool) -> Heard {
        Heard { song: song.into(), artist: "x".into(), plays, starred }
    }

    #[test]
    fn repeat_plays_count_less_and_a_star_counts() {
        assert!((weight(&h("a", 40, false)) - 5.358).abs() < 0.01);
        assert!((weight(&h("a", 4, false)) - 2.322).abs() < 0.01);
        assert_eq!(weight(&h("a", 0, true)), 3.0);
        assert!(likes(&h("a", 2, false)) && likes(&h("a", 0, true)) && !likes(&h("a", 1, false)));
    }

    #[test]
    fn more_people_beat_more_plays_and_what_i_know_is_left_out() {
        let mut rng = StdRng::seed_from_u64(1);
        let others = vec![vec![h("both", 4, false), h("one", 40, false), h("once", 1, false)], vec![h("both", 4, false)]];
        assert_eq!(others_picks(&[], &others, &[], 1, &mut rng), vec!["both"]);
        assert_eq!(others_picks(&[h("both", 1, false)], &others, &[], 5, &mut rng), vec!["one"]);
        assert!(others_picks(&[], &others, &["both".into(), "one".into()], 5, &mut rng).is_empty());
    }

    #[test]
    fn among_equals_the_draw_follows_weight_but_is_not_a_ranking() {
        let others = vec![vec![h("heavy", 1000, true), h("light", 2, false)]];
        let first: Vec<String> = (0..500).map(|s| others_picks(&[], &others, &[], 1, &mut StdRng::seed_from_u64(s)).remove(0)).collect();
        let light = first.iter().filter(|s| *s == "light").count();
        assert!(light > 0 && light < 250, "{light}");
    }

    #[test]
    fn only_a_date_next_to_today_is_accepted() {
        let now = 1_796_688_000_000; // 2026-12-08 00:00 UTC
        for ok in ["2026-12-07", "2026-12-08", "2026-12-09"] {
            assert!(day_ok(ok, now), "{ok}");
        }
        for bad in ["2026-12-06", "2026-12-10", "2026-13-01", "today", ""] {
            assert!(!day_ok(bad, now), "{bad}");
        }
    }

    #[test]
    fn too_much_listening_is_refused() {
        let many: Vec<Heard> = (0..=MAX_HEARD).map(|i| h(&format!("s{i}"), 1, false)).collect();
        assert!(validate(&many).is_err());
        assert!(validate(&many[..MAX_HEARD]).is_ok());
        assert!(validate(&[h("", 1, false)]).is_err());
        assert!(validate(&[h(&"a".repeat(129), 1, false)]).is_err());
        assert!(validate(&[h("a\n", 1, false)]).is_err());
    }
}
