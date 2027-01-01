//! Reads files with named sections of settings, such as descriptions of desktops.

use std::collections::BTreeMap;

/// Returns the settings of one section, where the last of two equal names counts.
pub fn section<'a>(text: &'a str, name: &str) -> BTreeMap<&'a str, &'a str> {
    let mut values = BTreeMap::new();
    let mut is_inside = false;
    for line in text.lines().map(str::trim) {
        if let Some(title) = line.strip_prefix('[') {
            is_inside = title.strip_suffix(']') == Some(name);
        } else if is_inside
            && !line.starts_with('#')
            && let Some((key, value)) = line.split_once('=')
        {
            values.insert(key.trim_end(), value.trim_start());
        }
    }
    values
}

/// Returns a setting that says something.
pub fn text<'a>(values: &BTreeMap<&str, &'a str>, key: &str) -> Option<&'a str> {
    values.get(key).copied().filter(|value| !value.is_empty())
}

pub fn is_on(values: &BTreeMap<&str, &str>, key: &str) -> bool {
    values.get(key).is_some_and(|value| value.eq_ignore_ascii_case("true"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_wanted_section_is_read() {
        let file =
            "Name=outside\n[Other]\nName=other\n[Wanted]\n# Name=comment\n Name = this = that \nEmpty=\nOn=True\n";
        let values = section(file, "Wanted");
        assert_eq!(text(&values, "Name"), Some("this = that"));
        assert_eq!(text(&values, "Empty"), None);
        assert!(is_on(&values, "On"));
        assert!(!is_on(&values, "Name"));
        assert!(section(file, "Missing").is_empty());
    }
}
