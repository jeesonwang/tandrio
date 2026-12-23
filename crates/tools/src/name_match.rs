// Bound the quadratic edit-distance calculation for untrusted names.
pub(crate) const MAX_NAME_BYTES: usize = 256;

#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum NameMatch {
    Exact,
    Substring,
    Similar,
    Distant,
}

/// Both names must be normalized and length-checked by the caller.
pub(crate) fn whole_name_match(query: &str, candidate: &str) -> (NameMatch, usize) {
    if query == candidate {
        return (NameMatch::Exact, 0);
    }
    let distance = strsim::damerau_levenshtein(query, candidate);
    let contains = |a: &str, b: &str| {
        a.len() >= 3 && (b.starts_with(a) || b.ends_with(a) || (a.len() >= 4 && b.contains(a)))
    };
    if contains(query, candidate) || contains(candidate, query) {
        return (NameMatch::Substring, distance);
    }
    let longest = query.chars().count().max(candidate.chars().count());
    let similarity = 1.0 - distance as f64 / longest as f64;
    let tier = if similarity >= 0.6 {
        NameMatch::Similar
    } else {
        NameMatch::Distant
    };
    (tier, distance)
}
