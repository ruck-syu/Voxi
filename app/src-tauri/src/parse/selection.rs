//! Unquoted noun phrases that refer to an ordered Finder selection or result list.

use regex::{Captures, Regex};
use std::sync::LazyLock;

pub(crate) const MARKER: &str = "__voxi_result_reference__";

pub(crate) static REFERENCES: LazyLock<Regex> = LazyLock::new(|| {
    let ordinal = r"first|second|third|fourth|fifth|sixth|seventh|eighth|ninth|tenth|eleventh|twelfth|thirteenth|fourteenth|fifteenth|last|\d+(?:st|nd|rd|th)";
    let names = r"files?|items?|ones?|1|things?|results|(?:file\s*)?names?";
    let types = r"folders?|images?|photos?|pictures?|pics?|pdfs?|videos?|documents?|docs?|screenshots?|archives?|zips?|installers?|audio|jpe?gs?|pngs?|heics?|webps?";
    let plural_types = r"(?:image|photo|picture|pic|pdf|video|document|doc|screenshot|archive|zip|installer|jpe?g|png|heic|webp)s|audio";
    let picked = r"i\s+(?:picked|selected|chose|highlighted)";
    Regex::new(&format!(
        r"(?ix)\x23(?P<hash>\d+)\b|\b(?:
          (?:the\s+)?(?P<edge>first|last)\s+(?P<count>\d+)(?:\s+{names})?|
          (?:these|those)\s+(?P<assert_count>\d+)(?:\s+{names})?|
          (?:the\s+)?(?P<ordinal>{ordinal})(?:\s+(?:selected\s+)?(?:(?P<ordinal_type>{types})|{names})(?:\s+{picked})?)?|
          (?:the\s+)?(?:file|item|number)\s+(?P<number>\d+)|
          (?:(?:only|just)\s+)?(?:all\s+(?:of\s+)?)?(?:(?:the|my)\s+)?(?:
            (?:these|those|listed|search|selected|chosen|highlighted)\s+(?:(?P<typed>{types})|{names})|
            (?P<filtered>{plural_types})\s+(?:from|in)\s+(?:(?:my|the)\s+)?selection|
            (?:(?P<picked_type>{types})|{names})\s+{picked}|
            (?:what|everything)\s+{picked}|
            (?P<single>(?:this|that)(?:\s+(?:(?P<single_type>{types})|{names}))?|it|file)|
            their\s+(?:file\s*)?names?|selection|selected|chosen|highlighted|them|these|those|results|everything|lot|all
          )|(?P<index>\d+)
        )\b"
    ))
    .expect("selection reference syntax")
});

pub(crate) fn type_noun<'a>(reference: &Captures<'a>) -> Option<&'a str> {
    ["typed", "picked_type", "single_type", "filtered", "ordinal_type"]
        .into_iter()
        .find_map(|name| reference.name(name).map(|m| m.as_str()))
}

pub(crate) fn position<'a>(reference: &Captures<'a>) -> Option<&'a str> {
    ["ordinal", "number", "index", "hash"]
        .into_iter()
        .find_map(|key| reference.name(key))
        .or_else(|| reference.name("edge").filter(|_| reference.name("count").is_some_and(|count| count.as_str() == "1")))
        .map(|word| word.as_str())
}

/// A transfer source can name one displayed row or several joined by "and".
pub(crate) fn row_references(text: &str) -> Option<Vec<(&str, Option<&str>)>> {
    static AND: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\s+and\s+").unwrap());
    let rows: Vec<(&str, Option<&str>)> = AND
        .split(text)
        .map(|part| {
            let reference = REFERENCES.captures(part)?;
            if reference.get(0)?.as_str() != part {
                return None;
            }
            let noun = type_noun(&reference);
            let folder = noun.is_some_and(|noun| noun.eq_ignore_ascii_case("folder") || noun.eq_ignore_ascii_case("folders"));
            (!folder).then_some((position(&reference)?, noun))
        })
        .collect::<Option<_>>()?;
    // "the first and second pdf" would count "first" in the whole list and
    // "second" among PDFs. Refuse mixed typed and untyped positions.
    let typed = rows.iter().filter(|(_, noun)| noun.is_some()).count();
    (typed == 0 || typed == rows.len()).then_some(rows)
}

/// Sort only accepts references to the whole selection. Typed or positional
/// references must never become a folder name or silently broaden the sort.
pub(crate) fn whole(text: &str) -> bool {
    static GENERIC_SET: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^(?:all\s+(?:of\s+)?)?(?:(?:the|my)\s+)?(?:files|items)$").unwrap());
    if GENERIC_SET.is_match(text) {
        return true;
    }
    REFERENCES.captures(text).is_some_and(|reference| {
        reference.get(0).is_some_and(|m| m.as_str() == text)
            && type_noun(&reference).is_none()
            && ["ordinal", "number", "index", "hash", "edge", "assert_count", "single"]
                .into_iter()
                .all(|name| reference.name(name).is_none())
    })
}

pub(crate) fn explicit(text: &str) -> bool {
    REFERENCES.find(text).is_some_and(|m| m.as_str() == text)
}
