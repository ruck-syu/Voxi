//! Creating folders and sorting folders or selected files into subfolders.

use super::{
    Pattern, RefusalReason, cap, checked_pat, pat,
    phrase::{bad_destination, clean_name, folder_target, split_arguments, starts_with_non_name_word, syntax_text, unquoted_text},
};
use crate::model::Intent;
use regex::Regex;
use std::sync::LazyLock;

static LIST_SEP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\s*,\s*(?:and\s+)?|\s+and\s+").unwrap());
/// Words that point at the Finder selection or result list, never a folder.
/// Quoted names (`sort "Files" by type`) stay literal folders.
static SELECTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:all|(?:all\s+(?:of\s+)?)?(?:(?:the|my)\s+)?(?:them|these|those|everything|selection|selected|chosen|highlighted|(?:(?:these|those|selected|chosen|highlighted|listed)\s+)?(?:files|items|results)))$").unwrap()
});
/// A typed selection such as "selected photos": not a folder name, and not
/// supported as a type filter, so it misses instead of sorting a folder.
static TYPED_SELECTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:(?:the|my)\s+)?(?:these|those|selected|chosen|highlighted|listed)\s+\S+$").unwrap());

fn list_name(text: &str) -> String {
    let text = text.trim();
    let text = if text.get(..4).is_some_and(|s| s.eq_ignore_ascii_case("for ")) { &text[4..] } else { text };
    clean_name(text)
}

fn folder_names(text: &str) -> Option<Vec<String>> {
    let unquoted = unquoted_text(text)?;
    static INSTRUCTION: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)(?:,|\band)\s*(?:put|move|copy|goes|rename|delete)\b").unwrap());
    if INSTRUCTION.is_match(&unquoted) {
        return None;
    }
    let mut start = 0;
    let mut names = Vec::new();
    for separator in LIST_SEP.find_iter(&unquoted) {
        names.push(list_name(&text[start..separator.start()]));
        start = separator.end();
    }
    names.push(list_name(&text[start..]));
    (!names.iter().any(String::is_empty)).then_some(names)
}

/// This word order has no "named" marker. Require each unquoted member to
/// look like a single name, and use quotes for prose or reserved words.
fn names_before_location(text: &str) -> Option<Intent> {
    static LOCATION: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^(.+?)\s+folders?\s+(?:in|on|inside|within|under)\s+(.+)$").unwrap());
    let syntax = syntax_text(text)?;
    let caps = LOCATION.captures(&syntax)?;
    let names = caps.get(1)?;
    let parent = &text[caps.get(2)?.range()];
    if bad_destination(parent) {
        return None;
    }
    let mut result = Vec::new();
    let mut start = names.start();
    let ends = LIST_SEP.find_iter(names.as_str()).map(|sep| (names.start() + sep.start(), names.start() + sep.end()));
    for (end, next) in ends.chain(std::iter::once((names.end(), names.end()))) {
        let raw = text[start..end].trim();
        start = next;
        let name = clean_name(raw);
        let is_quoted = super::phrase::quoted_ranges(raw).is_ok_and(|ranges| ranges == [(0, raw.len())]);
        if name.is_empty()
            || name.contains(['/', '\\'])
            || (!is_quoted
                && (bad_destination(raw)
                    || starts_with_non_name_word(raw)
                    || matches!(
                        raw.to_ascii_lowercase().as_str(),
                        "another"
                            | "others"
                            | "couple"
                            | "rest"
                            | "files"
                            | "folders"
                            | "new"
                            | "none"
                            | "here"
                            | "there"
                            | "several"
                            | "multiple"
                            | "everything"
                    )
                    || name.chars().all(|ch| ch.is_ascii_digit())
                    || !raw.chars().all(|ch| ch.is_alphanumeric() || "_-.".contains(ch))))
        {
            return None;
        }
        result.push(name);
    }
    Some(Intent::CreateFolders { names: result, parent: Some(clean_name(parent)) })
}

pub fn patterns() -> Vec<Pattern> {
    vec![
        pat(
            "create_folders_location_first",
            r"^(?:create|make|add|new)\s+(?:a\s+)?(?:new\s+)?folders?\s+(?:in|on|inside|within|under|to)\s+(.+)$",
            |c| {
                let rest = cap(c, 1)?;
                let (parent, names) = split_arguments(&rest, &["named", "called", "labeled", "labelled"])?;
                if bad_destination(parent) {
                    return None;
                }
                let parent = clean_name(parent);
                let names = folder_names(names)?;
                Some(Intent::CreateFolders { names, parent: Some(parent) })
            },
        ),
        pat(
            "create_folders",
            r"^(?:create|make|add|new)\s+(?:a\s+)?(?:new\s+)?folders?\s+(?:called\s+|named\s+|labelled\s+|labeled\s+|titled\s+|for\s+)?(.+)$",
            |c| {
                let raw = cap(c, 1)?;
                let outside = unquoted_text(&raw)?;
                let separators = ["in", "on", "inside", "within", "under", "to"];
                let has_location = outside.split_whitespace().any(|word| separators.iter().any(|p| word.eq_ignore_ascii_case(p)));
                let (names, parent) = if has_location {
                    let (names, parent) = split_arguments(&raw, &separators)?;
                    if bad_destination(parent) {
                        return None;
                    }
                    (folder_names(names)?, Some(clean_name(parent)))
                } else {
                    (folder_names(&raw)?, None)
                };
                Some(Intent::CreateFolders { names, parent })
            },
        ),
        pat("create_named_folders_before_location", r"^(?:create|make|add|new)\s+(.+)$", |c| names_before_location(&cap(c, 1)?)),
        checked_pat(
            "sort",
            r"^(?:sort|organize|organise|group|tidy\s+up|clean\s*up)(?:\s+(.+?))?\s+(?:by|into)\s+(type|types|kind|file\s+type|extension|month|months|date)(?:\s+folders?)?(?P<recursive>\s+(?:including|with|and|plus)\s+(?:the\s+)?(?:sub-?folders?|nested\s+folders?|subdirectories|sub\s+folders))?$",
            |c| {
                let by = c.get(2)?.as_str().to_ascii_lowercase();
                let by_month = by.starts_with("month") || by == "date";
                let include_subfolders = c.name("recursive").is_some();
                let Some(raw) = c.get(1).map(|m| m.as_str().trim()).filter(|target| !SELECTION.is_match(target)) else {
                    return Some(if include_subfolders {
                        Err(RefusalReason::UnsupportedFilter)
                    } else if by_month {
                        Ok(Intent::SortSelectionByMonth)
                    } else {
                        Ok(Intent::SortSelectionByType)
                    });
                };
                if TYPED_SELECTION.is_match(raw) {
                    return None;
                }
                let folder = match folder_target(raw) {
                    Ok(folder) => folder?,
                    Err(reason) => return Some(Err(reason)),
                };
                Some(Ok(if by_month {
                    Intent::SortByMonth { folder, include_subfolders }
                } else {
                    Intent::SortByType { folder, include_subfolders }
                }))
            },
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::parse;

    #[test]
    fn names_can_precede_a_located_folder_noun() {
        for location in ["in", "on", "inside", "within", "under"] {
            for (subject, names) in [
                ("Archive and Backup folders", ["Archive", "Backup"]),
                (r#""Atlas and Birch" and "Cedar" folder"#, ["Atlas and Birch", "Cedar"]),
            ] {
                assert_eq!(
                    parse(&format!("Make {subject} {location} Desktop")).unwrap(),
                    Intent::CreateFolders { names: names.map(str::to_string).to_vec(), parent: Some("Desktop".into()) }
                );
            }
        }
        for subject in ["a", "an", "the", "some", "some and Backup", "Archive and many", "several", "3"] {
            assert!(parse(&format!("Make {subject} folders on Desktop")).is_err(), "{subject}");
        }
        assert_eq!(
            parse("Make \"Some\" folder on Desktop").unwrap(),
            Intent::CreateFolders { names: vec!["Some".into()], parent: Some("Desktop".into()) }
        );
    }
}
