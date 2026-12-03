// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: PolyForm-Shield-1.0.0

//! Identifier matching for completion: prefix and camel-hump.
//!
//! The one definition of "what the user typed matches this name", shared by
//! the index-side type search and the completion generators so a type and a
//! member are matched by the same rule.

/// How well a typed pattern matches a candidate name. Lower is better.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NameMatch {
    /// Identical, including case.
    Exact,
    /// Case-sensitive prefix (`Arr` -> `ArrayList`).
    Prefix,
    /// Case-insensitive prefix (`arr` -> `ArrayList`).
    PrefixIgnoreCase,
    /// Camel-hump initials (`gEm` -> `getEmail`, `HM` -> `HashMap`).
    CamelHump,
}

/// Classify how `pattern` matches `candidate`; `None` when it does not.
/// An empty pattern matches everything as a case-sensitive prefix.
#[must_use]
pub fn match_name(pattern: &str, candidate: &str) -> Option<NameMatch> {
    if pattern.is_empty() {
        return Some(NameMatch::Prefix);
    }
    if pattern == candidate {
        return Some(NameMatch::Exact);
    }
    if candidate.starts_with(pattern) {
        return Some(NameMatch::Prefix);
    }
    if starts_with_ignore_case(candidate, pattern) {
        return Some(NameMatch::PrefixIgnoreCase);
    }
    camel_hump_matches(pattern, candidate).then_some(NameMatch::CamelHump)
}

/// Case-insensitive prefix check without allocating lowercased copies.
#[must_use]
pub fn starts_with_ignore_case(candidate: &str, pattern: &str) -> bool {
    if pattern.is_ascii() && candidate.is_ascii() {
        let cand_bytes = candidate.as_bytes();
        let pat_bytes = pattern.as_bytes();
        return cand_bytes.len() >= pat_bytes.len()
            && cand_bytes[..pat_bytes.len()].eq_ignore_ascii_case(pat_bytes);
    }
    let mut candidate_chars = candidate.chars();
    pattern.chars().all(|p| {
        candidate_chars
            .next()
            .is_some_and(|c| c.to_lowercase().eq(p.to_lowercase()))
    })
}

/// Camel-hump match: the first character matches the first character of the
/// candidate, and every further pattern character either continues directly
/// after the previous match or starts a later word (an uppercase letter, a
/// digit, or the character after `_`/`$`).
#[must_use]
pub fn camel_hump_matches(pattern: &str, candidate: &str) -> bool {
    if pattern.is_empty() {
        return true;
    }
    if candidate.is_empty() {
        return false;
    }
    if pattern.is_ascii() && candidate.is_ascii() {
        return camel_hump_matches_ascii(pattern.as_bytes(), candidate.as_bytes());
    }
    camel_hump_matches_unicode(pattern, candidate)
}

fn camel_hump_matches_ascii(pattern: &[u8], candidate: &[u8]) -> bool {
    if pattern.len() > candidate.len() || !candidate[0].eq_ignore_ascii_case(&pattern[0]) {
        return false;
    }
    if pattern.len() == 1 {
        return true;
    }

    // Fast path for identifiers up to 128 ASCII bytes: zero-allocation bitmask DP.
    // Bit `i` in `reachable` is 1 iff `pattern[..=p]` matched ending at `candidate[i]`.
    if candidate.len() <= 128 {
        let mut word_starts = 1u128; // index 0 is always a word start
        for i in 1..candidate.len() {
            let cur = candidate[i];
            let prev = candidate[i - 1];
            if cur.is_ascii_uppercase()
                || (cur.is_ascii_digit() && !prev.is_ascii_digit())
                || prev == b'_'
                || prev == b'$'
            {
                word_starts |= 1u128 << i;
            }
        }

        let mut reachable = 1u128; // pattern[0] matched at index 0
        for &wanted in &pattern[1..] {
            // Next position can either continue immediately after a match (`reachable << 1`)
            // or jump to any later word start after the earliest reachable match.
            let earliest = reachable.trailing_zeros();
            let after_earliest = if earliest + 1 >= 128 {
                0
            } else {
                !0u128 << (earliest + 1)
            };
            let candidates_mask = (reachable << 1) | (word_starts & after_earliest);

            let mut next_reachable = 0u128;
            let mut mask = candidates_mask;
            while mask != 0 {
                let idx = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                if idx < candidate.len() && candidate[idx].eq_ignore_ascii_case(&wanted) {
                    next_reachable |= 1u128 << idx;
                }
            }
            if next_reachable == 0 {
                return false;
            }
            reachable = next_reachable;
        }
        return true;
    }

    // Polynomial O(|P| * |C|) DP fallback for very long ASCII identifiers (> 128 bytes).
    let mut is_start = vec![false; candidate.len()];
    is_start[0] = true;
    for i in 1..candidate.len() {
        let cur = candidate[i];
        let prev = candidate[i - 1];
        is_start[i] = cur.is_ascii_uppercase()
            || (cur.is_ascii_digit() && !prev.is_ascii_digit())
            || prev == b'_'
            || prev == b'$';
    }

    let mut reachable = vec![false; candidate.len()];
    reachable[0] = true;
    let mut next_reachable = vec![false; candidate.len()];
    for &wanted in &pattern[1..] {
        next_reachable.fill(false);
        let mut seen_prior = false;
        let mut any = false;
        for i in 0..candidate.len() {
            let can_enter = (i > 0 && reachable[i - 1]) || (seen_prior && is_start[i]);
            if can_enter && candidate[i].eq_ignore_ascii_case(&wanted) {
                next_reachable[i] = true;
                any = true;
            }
            if reachable[i] {
                seen_prior = true;
            }
        }
        if !any {
            return false;
        }
        std::mem::swap(&mut reachable, &mut next_reachable);
    }
    true
}

fn camel_hump_matches_unicode(pattern: &str, candidate: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let candidate: Vec<char> = candidate.chars().collect();
    if pattern.len() > candidate.len() || !candidate[0].to_lowercase().eq(pattern[0].to_lowercase())
    {
        return false;
    }
    if pattern.len() == 1 {
        return true;
    }

    let is_start: Vec<bool> = (0..candidate.len())
        .map(|i| i == 0 || is_word_start(&candidate, i))
        .collect();

    let mut reachable = vec![false; candidate.len()];
    reachable[0] = true;
    let mut next_reachable = vec![false; candidate.len()];
    for &wanted in &pattern[1..] {
        next_reachable.fill(false);
        let mut seen_prior = false;
        let mut any = false;
        for i in 0..candidate.len() {
            let can_enter = (i > 0 && reachable[i - 1]) || (seen_prior && is_start[i]);
            if can_enter && candidate[i].to_lowercase().eq(wanted.to_lowercase()) {
                next_reachable[i] = true;
                any = true;
            }
            if reachable[i] {
                seen_prior = true;
            }
        }
        if !any {
            return false;
        }
        std::mem::swap(&mut reachable, &mut next_reachable);
    }
    true
}

fn is_word_start(candidate: &[char], position: usize) -> bool {
    let current = candidate[position];
    if position == 0 {
        return true;
    }
    let previous = candidate[position - 1];
    current.is_uppercase()
        || (current.is_ascii_digit() && !previous.is_ascii_digit())
        || previous == '_'
        || previous == '$'
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_matches() {
        assert_eq!(match_name("getEmail", "getEmail"), Some(NameMatch::Exact));
        assert_eq!(match_name("Arr", "ArrayList"), Some(NameMatch::Prefix));
        assert_eq!(
            match_name("arr", "ArrayList"),
            Some(NameMatch::PrefixIgnoreCase)
        );
        assert_eq!(match_name("gEm", "getEmail"), Some(NameMatch::CamelHump));
        assert_eq!(match_name("HM", "HashMap"), Some(NameMatch::CamelHump));
        assert_eq!(match_name("hMap", "HashMap"), Some(NameMatch::CamelHump));
        assert_eq!(match_name("sBld", "StringBuilder"), None);
        assert_eq!(
            match_name("sB", "StringBuilder"),
            Some(NameMatch::CamelHump)
        );
    }

    #[test]
    fn hump_requires_the_first_letter_and_word_boundaries() {
        assert!(!camel_hump_matches("mail", "getEmail"));
        assert!(!camel_hump_matches("xM", "HashMap"));
        assert!(camel_hump_matches("gEma", "getEmail"));
        assert!(camel_hump_matches("TE", "TIMEOUT_ERROR"));
        assert!(!camel_hump_matches("gEmz", "getEmail"));
    }

    #[test]
    fn hump_handles_adversarial_uppercase_without_exponential_blowup() {
        let candidate = "A".repeat(40);
        let pattern = format!("{}Z", "a".repeat(25));
        assert!(!camel_hump_matches(&pattern, &candidate));

        // Also exercise the >128-byte ASCII DP path and Unicode path.
        let long_candidate = format!("{}Tail", "Abc".repeat(50));
        assert!(camel_hump_matches("AT", &long_candidate));
        assert!(!camel_hump_matches("AZ", &long_candidate));
        assert!(camel_hump_matches("gÜ", "getÜber"));
        assert!(starts_with_ignore_case("ArrayList", "arr"));
        assert!(!starts_with_ignore_case("Ar", "arr"));
    }
}
