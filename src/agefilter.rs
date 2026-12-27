//! `--older-than` / `--newer-than` for file lists (`dux biggest`): ages as
//! a number with a unit d (days), w (weeks), m (30-day months) or y
//! (365-day years); a bare number means days. Age is from mtime only.

/// Seconds in an age like `90d`, `2w`, `6m`, `1y` or `30`.
pub fn parse_age(s: &str) -> Result<i64, String> {
    let s = s.trim();
    let (num, unit) = match s.char_indices().find(|(_, c)| !c.is_ascii_digit()) {
        Some((i, _)) => (&s[..i], &s[i..]),
        None => (s, "d"),
    };
    let n: i64 = num
        .parse()
        .map_err(|_| format!("`{s}` is not an age like 90d, 2w, 6m or 1y"))?;
    let day = match unit.to_ascii_lowercase().as_str() {
        "d" => 1,
        "w" => 7,
        "m" => 30,
        "y" => 365,
        _ => return Err(format!("`{s}`: the unit must be d, w, m or y")),
    };
    n.checked_mul(day)
        .and_then(|d| d.checked_mul(86_400))
        .filter(|v| *v <= 100 * 365 * 86_400)
        .ok_or_else(|| format!("`{s}` is too long an age"))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AgeFilter {
    pub older_than: Option<i64>,
    pub newer_than: Option<i64>,
}

impl AgeFilter {
    pub fn parse(older: Option<&str>, newer: Option<&str>) -> Result<Self, String> {
        let f = AgeFilter {
            older_than: older.map(parse_age).transpose()?,
            newer_than: newer.map(parse_age).transpose()?,
        };
        if let (Some(o), Some(n)) = (f.older_than, f.newer_than) {
            if o >= n {
                return Err("--older-than must be shorter than --newer-than".into());
            }
        }
        Ok(f)
    }

    pub fn active(&self) -> bool {
        self.older_than.is_some() || self.newer_than.is_some()
    }

    /// Does a file last changed at `mtime` pass at time `now`?
    pub fn matches(&self, mtime: i64, now: i64) -> bool {
        let age = now.saturating_sub(mtime).max(0);
        self.older_than.is_none_or(|o| age >= o) && self.newer_than.is_none_or(|n| age < n)
    }

    pub fn label(&self) -> String {
        let d = |s: i64| format!("{}d", s / 86_400);
        match (self.older_than, self.newer_than) {
            (Some(o), Some(n)) => format!("changed {} to {} ago", d(o), d(n)),
            (Some(o), None) => format!("unchanged for {}+", d(o)),
            (None, Some(n)) => format!("changed in the last {}", d(n)),
            (None, None) => String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units_and_filter() {
        assert_eq!(parse_age("90d"), Ok(90 * 86_400));
        assert_eq!(parse_age("2w"), Ok(14 * 86_400));
        assert_eq!(parse_age("6m"), Ok(180 * 86_400));
        assert_eq!(parse_age("1y"), Ok(365 * 86_400));
        assert_eq!(parse_age("30"), Ok(30 * 86_400));
        assert_eq!(parse_age("1Y"), Ok(365 * 86_400));
        for bad in ["", "d", "-3d", "3h", "1.5d", "999999999999y"] {
            assert!(parse_age(bad).is_err(), "{bad}");
        }
        let now = 1_800_000_000;
        let f = AgeFilter::parse(Some("90d"), None).unwrap();
        assert!(f.matches(now - 91 * 86_400, now));
        assert!(!f.matches(now - 10 * 86_400, now));
        assert!(!f.matches(now + 1000, now), "future mtime is age 0");
        let g = AgeFilter::parse(Some("1w"), Some("1m")).unwrap();
        assert!(g.matches(now - 10 * 86_400, now));
        assert!(!g.matches(now - 40 * 86_400, now));
        assert!(!g.matches(now - 86_400, now));
        assert!(AgeFilter::parse(Some("1m"), Some("1w")).is_err());
        assert!(!AgeFilter::default().active());
        assert_eq!(f.label(), "unchanged for 90d+");
    }
}
