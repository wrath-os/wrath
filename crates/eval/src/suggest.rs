//! "Did you mean" suggestions for misspelled names.

/// A `help:` note naming the closest candidate, if one is close enough to be a likely typo.
pub(crate) fn did_you_mean<'a>(
    name: &str,
    candidates: impl IntoIterator<Item = &'a String>,
) -> Option<String> {
    closest(name, candidates.into_iter().map(String::as_str))
        .map(|candidate| format!("help: did you mean `{candidate}`?"))
}

/// The candidate closest to `name`, when it's close enough to be a likely typo.
pub fn closest<'a>(name: &str, candidates: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    let limit = (name.chars().count() / 3).max(1);
    candidates
        .into_iter()
        .map(|candidate| (strsim::osa_distance(name, candidate), candidate))
        .filter(|(distance, _)| *distance <= limit)
        .min()
        .map(|(_, candidate)| candidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggests_close_names_only() {
        let names = ["hostname", "timezone", "port"];

        assert_eq!(closest("hostnme", names), Some("hostname"));
        // Two letters swapped are one edit.
        assert_eq!(closest("prot", names), Some("port"));
        assert_eq!(closest("enable", names), None);
    }
}
