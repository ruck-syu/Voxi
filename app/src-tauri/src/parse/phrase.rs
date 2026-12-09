//! Text cleanup and the shared "subject phrase" grammar: the part of a command
//! that names what to act on, e.g. "PDFs larger than 5 MB from Downloads".

use super::dates;
use crate::model::{DateField, DayRef, Destination, FileType, Filter, Source};
use chrono::{Duration, NaiveDate};
use regex::Regex;
use std::sync::LazyLock;

macro_rules! re {
    ($s:expr) => {
        LazyLock::new(|| Regex::new($s).unwrap())
    };
}

static LEAD_FILLER: LazyLock<Regex> = re!(
    r"(?i)^(?:(?:hey|ok|okay|so|well|alright|um|uh|erm|ah)[,]?\s+)*(?:voxi[,]?\s+)?(?:help\s+me\s+)?(?:would\s+you\s+mind\s+|(?:can|could|would|will)\s+you\s+|please[,]?\s+|kindly\s+|go\s+ahead\s+and\s+|i\s+want\s+(?:you\s+)?to\s+|i'?d\s+like\s+(?:you\s+)?to\s+|i\s+need\s+(?:you\s+)?to\s+|let's\s+|(?:um|uh|erm|ah)[,]?\s+)*"
);
static TRAIL_FILLER: LazyLock<Regex> = re!(r"(?i)(?:,?\s+(?:please|for\s+me|right\s+now|now|thanks|thank\s+you|period|full\s+stop))+$");
/// "move X in Downloads over to Documents": "over" and "across" before a destination.
static OVER_TO: LazyLock<Regex> = re!(r"(?i)\s+(?:over|across)\s+(to|into)\b");
static TRAIL_PUNCT: LazyLock<Regex> = re!(r"[.!?;:,\s]+$");
static SPOKEN_DOT: LazyLock<Regex> =
    re!(r"(?i)(\w)\s+dot\s+(pdf|png|jpe?g|heic|webp|gif|txt|md|zip|docx?|xlsx?|pptx?|csv|mov|mp4|dmg|pkg|key|pages|numbers)\b");
/// "every dot mov file" -> "mov files": a spoken extension after a quantifier.
static QUANTIFIED_DOT: LazyLock<Regex> = re!(r"(?i)\b(?:every|any|all|each)\s+dot\s+([a-z0-9]{2,5})\s+files?\b");
/// "every video file", "any PDF files" -> "video files", "PDF files".
static QUANTIFIED_TYPE: LazyLock<Regex> = re!(r"(?i)\b(?:every|any|each)\s+(?:(?:the|my)\s+)?([a-z0-9]+)\s+files?\b");
/// "any photos", "any installers": "any" adds nothing to a set.
static ANY: LazyLock<Regex> = re!(r"(?i)\bany\s+");
static FILLER_WORDS: LazyLock<Regex> = re!(r"(?i)\b(?:all\s+of\s+|all\s+|the\s+|my\s+|every\s+|each\s+|whole\s+|please\s+)");
static FILE_QUANTIFIER: LazyLock<Regex> = re!(r"(?i)\b(?:every|all(?:\s+of)?)\s+(?:(?:the|my)\s+)?file\b(\s+names?\b)?");
/// "in Downloads, delete PDFs", "to Archive, move X": the comma after a
/// leading folder goes, so it never becomes part of the folder's name.
static LEADING_SCOPE_COMMA: LazyLock<Regex> =
    re!(r#"(?i)^((?:in|inside|within|on|under|to|into|over\s+to)\s+(?:"[^"]+"|'[^']+'|[^\s,]+(?:\s+folder)?)),\s+"#);
/// "videos in Desktop dated within the last week": "dated" adds nothing.
static DATED: LazyLock<Regex> = re!(r"(?i)\s+(?:(?:that|which)\s+(?:are|is)\s+|are\s+|is\s+)?dated\b");
static COMMA_BEFORE_KEYWORD: LazyLock<Regex> = re!(r"(?i),\s+(to|into|in|from|as|on)\s+");
/// A dictated "bin it: budget.txt" carries no information in "it:".
static LEADING_IT: LazyLock<Regex> = re!(r"(?i)\b(?:it|that|this)\s*:\s+");
static SPACES: LazyLock<Regex> = re!(r"\s+");

/// Cleans dictated or typed text: drops politeness and filler words, trailing
/// punctuation that Wispr Flow adds, and turns spoken numbers into digits.
/// This is a grammar helper, not a checked parser entry point. External
/// ingress (scope and shortcut lookup) must call `super::check_length` first.
pub fn normalize(text: &str) -> String {
    // Dictation often produces curly quotes; they mean the same as straight ones.
    let straight = text.replace(['“', '”'], "\"").replace(['‘', '’'], "'");
    let mut s = SPACES.replace_all(straight.trim(), " ").to_string();
    s = map_unquoted(&s, |part| LEADING_IT.replace_all(part, "").to_string());
    s = map_unquoted(&s, |part| OVER_TO.replace_all(part, " $1").to_string());
    static OVER_IN: LazyLock<Regex> = re!(r"(?i)\s+over\s+(in|on|inside)\s+");
    s = map_unquoted(&s, |part| OVER_IN.replace_all(part, " $1 ").to_string());
    s = map_unquoted(&s, |part| QUANTIFIED_DOT.replace_all(part, "$1 files").to_string());
    s = map_unquoted(&s, |part| SPOKEN_DOT.replace_all(part, "$1.$2").to_string());
    s = TRAIL_PUNCT.replace(&s, "").to_string();
    s = LEAD_FILLER.replace(&s, "").to_string();
    static JUST_NOW: LazyLock<Regex> = re!(r"(?i)\bjust\s+now$");
    if !JUST_NOW.is_match(&s) {
        s = TRAIL_FILLER.replace(&s, "").to_string();
    }
    s = LEADING_SCOPE_COMMA.replace(&s, "$1 ").to_string();
    s = map_unquoted(&s, dates::normalize_dated);
    s = map_unquoted(&s, |part| DATED.replace_all(part, "").to_string());
    s = COMMA_BEFORE_KEYWORD.replace_all(&s, " $1 ").to_string();
    // Filler words, but not inside quoted names.
    s = map_unquoted(&s, |part| {
        let part = QUANTIFIED_TYPE.replace_all(part, |c: &regex::Captures| {
            let word = &c[1];
            if word.eq_ignore_ascii_case("file") { "files".to_string() } else { format!("{word} files") }
        });
        ANY.replace_all(&part, "").to_string()
    });
    // Preserve an explicit quantifier before singular named types: stripping
    // "each" first would turn "each scan PDF" into a literal item "scan PDF".
    static EACH_NAMED_TYPE: LazyLock<Regex> = re!(r"(?i)\b(?:each|every)\s+(\w+)\s+(pdf|image|photo|video|document)\b");
    s = map_unquoted(&s, |part| {
        EACH_NAMED_TYPE
            .replace_all(part, |c: &regex::Captures| {
                let name = &c[1];
                if vague(name)
                    || NOT_A_NAME.contains(&name.to_ascii_lowercase().as_str())
                    || KNOWN_FOLDERS.contains(&name.to_ascii_lowercase().as_str())
                    || type_word(name).is_some()
                {
                    c[0].to_string()
                } else {
                    format!("{} files named \"{}\"", &c[2], name)
                }
            })
            .to_string()
    });
    s = map_unquoted(&s, |part| {
        FILE_QUANTIFIER
            .replace_all(part, |c: &regex::Captures| {
                c.get(1).map_or_else(|| "files".to_string(), |names| format!("file{}", names.as_str()))
            })
            .to_string()
    });
    s = map_unquoted(&s, |part| FILLER_WORDS.replace_all(part, "").to_string());
    s = map_unquoted(&s, |part| {
        part.split(' ').map(|tok| word_number(tok).map(|n| n.to_string()).unwrap_or_else(|| tok.to_string())).collect::<Vec<_>>().join(" ")
    });
    s = SPACES.replace_all(s.trim(), " ").to_string();
    TRAIL_PUNCT.replace(&s, "").to_string()
}

pub(crate) fn map_unquoted(s: &str, f: impl Fn(&str) -> String) -> String {
    let Ok(ranges) = quoted_ranges(s) else { return s.to_string() };
    let mut out = String::new();
    let mut end = 0;
    for (start, next) in ranges {
        out.push_str(&f(&s[end..start]));
        out.push_str(&s[start..next]);
        end = next;
    }
    out.push_str(&f(&s[end..]));
    out
}

/// Quoted names are literal. Apostrophes inside words aren't quote delimiters.
pub(crate) fn quoted_ranges(s: &str) -> Result<Vec<(usize, usize)>, ()> {
    let mut ranges = Vec::new();
    let mut open = None;
    for (i, ch) in s.char_indices() {
        match open {
            Some((start, quote)) if ch == quote => {
                ranges.push((start, i + ch.len_utf8()));
                open = None;
            }
            Some(_) => {}
            None if ch == '"' || (ch == '\'' && (i == 0 || s[..i].ends_with(char::is_whitespace))) => open = Some((i, ch)),
            None => {}
        }
    }
    if open.is_some() { Err(()) } else { Ok(ranges) }
}

fn overlaps_quote(ranges: &[(usize, usize)], start: usize, end: usize) -> bool {
    ranges.iter().any(|(a, b)| start < *b && end > *a)
}

pub(crate) fn unquoted_text(s: &str) -> Option<String> {
    let mut out = s.to_string();
    for (start, end) in quoted_ranges(s).ok()?.into_iter().rev() {
        out.replace_range(start..end, &" ".repeat(end - start));
    }
    Some(out)
}

/// Mask quoted spans with non-whitespace barriers, keeping byte offsets.
pub(crate) fn syntax_text(s: &str) -> Option<String> {
    let mut out = s.to_string();
    for (start, end) in quoted_ranges(s).ok()?.into_iter().rev() {
        out.replace_range(start..end, &"_".repeat(end - start));
    }
    Some(out)
}

fn quoted(s: &str) -> bool {
    quoted_ranges(s).is_ok_and(|ranges| ranges == vec![(0, s.len())])
}

/// Exactly one unquoted separator: ambiguous bare names must be quoted.
pub fn split_arguments<'a>(text: &'a str, separators: &[&str]) -> Option<(&'a str, &'a str)> {
    let ranges = quoted_ranges(text).ok()?;
    let mut found = None;
    for word in WORD.find_iter(text) {
        if separators.iter().any(|s| word.as_str().eq_ignore_ascii_case(s)) && !overlaps_quote(&ranges, word.start(), word.end()) {
            if found.is_some() {
                return None;
            }
            found = Some((word.start(), word.end()));
        }
    }
    let (start, end) = found?;
    let (left, right) = (text[..start].trim(), text[end..].trim());
    (!left.is_empty() && !right.is_empty()).then_some((left, right))
}

/// A folder location has one unquoted separator and a single child name.
pub(super) fn folder_target(text: &str) -> Result<Option<Destination>, super::RefusalReason> {
    let outside = unquoted_text(text).ok_or(super::RefusalReason::MalformedInput)?;
    if !outside.split_whitespace().any(|word| word.eq_ignore_ascii_case("in")) {
        return Ok((!bad_destination(text)).then(|| clean_name(text).into()));
    }
    let (child, parent) = split_arguments(text, &["in"]).ok_or(super::RefusalReason::InvalidFolderLocation)?;
    if child.contains('/') || [child, parent].iter().any(|part| quoted_ranges(part).is_ok_and(|ranges| !ranges.is_empty()) && !quoted(part))
    {
        return Err(super::RefusalReason::InvalidFolderLocation);
    }
    // The unquoted phrase may name an existing folder even when a part
    // is too vague to use for creating one.
    let literal = (!text.contains('/') && quoted_ranges(text).is_ok_and(|ranges| ranges.is_empty())).then(|| clean_name(text));
    let existing_only = bad_destination(child) || bad_destination(parent);
    if existing_only && (literal.is_none() || bad_destination_syntax(child) || bad_destination_syntax(parent)) {
        return Ok(None);
    }
    Ok(Some(Destination::InFolder { folder: clean_name(child), parent: clean_name(parent), literal, existing_only }))
}

pub(super) fn set_once<T>(slot: &mut Option<T>, value: T) -> Option<()> {
    if slot.is_some() {
        return None;
    }
    *slot = Some(value);
    Some(())
}

fn word_number(tok: &str) -> Option<u32> {
    let n = match tok.to_ascii_lowercase().as_str() {
        "one" => 1,
        "two" => 2,
        "three" => 3,
        "four" => 4,
        "five" => 5,
        "six" => 6,
        "seven" => 7,
        "eight" => 8,
        "nine" => 9,
        "ten" => 10,
        "eleven" => 11,
        "twelve" => 12,
        "fifteen" => 15,
        "twenty" => 20,
        "thirty" => 30,
        "forty" => 40,
        "fifty" => 50,
        "sixty" => 60,
        "ninety" => 90,
        "hundred" => 100,
        _ => return None,
    };
    Some(n)
}

/// Strips matching quotes and a trailing " folder" from a name.
pub fn clean_name(s: &str) -> String {
    let s = s.trim();
    if quoted(s) {
        return s[1..s.len() - 1].to_string();
    }
    let s = s.trim().trim_matches(['"', '\'']).trim();
    let s = s.strip_suffix(" folder").unwrap_or(s);
    let s = s.strip_prefix("folder ").or_else(|| s.strip_prefix("Folder ")).unwrap_or(s);
    s.trim().to_string()
}

/// Drops the spoken words around a name: "the file claude.dmg",
/// "claude.dmg file" -> "claude.dmg".
fn clean_item(s: &str) -> String {
    let s = s.trim();
    if quoted(s) {
        return clean_name(s);
    }
    for word in ["file", "folder"] {
        let lower = s.to_lowercase();
        if lower.starts_with(&format!("{word} ")) {
            let name = s[word.len() + 1..].trim();
            return if quoted(name) { clean_name(name) } else { name.to_string() };
        }
        if s.ends_with(&format!(" {word}")) {
            return clean_name(&s[..s.len() - word.len() - 1]);
        }
    }
    s.to_string()
}

pub fn has_extension(name: &str) -> bool {
    let base = name.rsplit('/').next().unwrap_or(name);
    match base.rsplit_once('.') {
        Some((stem, ext)) => !stem.is_empty() && (1..=8).contains(&ext.len()) && ext.chars().all(|c| c.is_ascii_alphanumeric()),
        None => false,
    }
}

/// A size number: "500", "1.5", "a", "an", or "one" (for 1, as in "a gig").
const SIZE_NUMBER: &str = r"(\d+(?:\.\d+)?|an?|one)";
/// A size unit, with its spoken forms: gigs, megs, kilobytes.
const SIZE_UNIT: &str = r"(kbs?|kilobytes?|k|mbs?|megs?|megabytes?|m|gbs?|gigs?|gigabytes?|g|tbs?|terabytes?|t)";
static SIZE_LARGER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?i)\b(?:(?:larger|bigger|greater|more|heavier)\s+than|weigh(?:s|ing)?\s+(?:more\s+than|over|above)|exceed(?:s|ing)?|over|above|at\s+least)\s+{SIZE_NUMBER}\s*{SIZE_UNIT}\b"))
        .unwrap()
});
static SIZE_SMALLER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?i)\b(?:(?:smaller|less|lighter)\s+than|weigh(?:s|ing)?\s+(?:less\s+than|under|below)|under|below|at\s+most|up\s+to)\s+{SIZE_NUMBER}\s*{SIZE_UNIT}\b"))
        .unwrap()
});
static BETWEEN_SIZE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"(?i)\bbetween\s+{SIZE_NUMBER}\s*{SIZE_UNIT}?\s+and\s+{SIZE_NUMBER}\s*{SIZE_UNIT}?\b")).unwrap());
/// "larger than 500 MB but smaller than 1 GB": "but" joins two size limits.
static BUT_SIZE: LazyLock<Regex> = re!(r"(?i)\bbut\s+((?:smaller|larger|bigger|less|more|under|over|at)\b)");
/// "1 GB or more", "500 MB or less": the size and the "or" phrase both go.
static SIZE_OR_MORE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?i)\b{SIZE_NUMBER}\s*{SIZE_UNIT}?\s+(?:or\s+more|or\s+larger|or\s+bigger|and\s+(?:up|more))\b")).unwrap()
});
static SIZE_OR_LESS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?i)\b{SIZE_NUMBER}\s*{SIZE_UNIT}?\s+(?:or\s+less|or\s+smaller|and\s+(?:under|less|below))\b")).unwrap()
});
/// "with spaces in their names" filters on the words, not on names: refused.
static NAME_VALUE_REFUSED: LazyLock<Regex> = re!(
    r"(?i)\b(?:with|containing|that\s+(?:has|have|contains?)|which\s+(?:has|have))\s+(?:spaces|numbers|digits|letters|capitals|capital\s+letters|dashes|underscores|symbols)\b"
);
/// Time words the parser cannot turn into dates: refused, not read as folder names.
static TIME_WORDS: LazyLock<Regex> = re!(
    r"(?i)\b(?:weekends?|mornings?|afternoons?|evenings?|tonight|last\s+night|last\s+(?:hour|quarter)|week\s+before|month\s+before|before\s+last|ago|lately|just\s+now|(?:other|past)\s+(?:day|week|fortnight|while)|(?:from|in|during|over)\s+(?:(?:back|the|around)\s+)*(?:winter|summer|spring|autumn|fall|holidays?|midsummer)\b|from\s+(?:around|roughly|sometime|early-ish|last-ish|way\s+back|back\s+in|day|week|time|start|end|gap|lockdown|pandemic|golden)\b|(?:from|during)\s+[^,]+?\s+(?:season|period|break|series)\b)\b"
);
/// Unsupported filter syntax must not fall through to a guessed item/folder.
static UNREAD_FILTER: LazyLock<Regex> = re!(
    r"(?i)\b(?:(?:older|newer|larger|bigger|smaller|less|more)\s+than|(?:over|under|above|below|at\s+least|at\s+most|up\s+to)\s+\d+|before|after|since|until|between|(?:month|year)\s+\d+|(?:from|in|on|during)\s+\d{4}\b|\d{1,2}/\d{1,2}/\d{4}|\d+(?:st|nd|rd|th)\s+(?:day|week|month|year))\b"
);
/// "Desktop screenshots": a folder word, then a type.
static FOLDER_PREFIX: LazyLock<Regex> = re!(r"(?i)^(desktop|downloads|documents|pictures|screenshots|movies|music)\s+(.+)$");
/// "and in Documents" once a filter before it is removed: the connector goes.
static CONNECTOR_BEFORE_PREP: LazyLock<Regex> = re!(r"(?i)\s+(?:and|or)\s+((?:in|from|on|inside|within)\b)");
static OLDER: LazyLock<Regex> = re!(
    r"(?i)\b(?:older\s+than|more\s+than|over|before|not\s+(?P<verb>opened|modified|touched|used|edited|changed|updated)\s+in)\s+(?P<n>\d+|a|an)\s*(?P<unit>days?|weeks?|months?|years?)(?:\s+old|\s+ago)?\b"
);
/// A numbered span is rolling ("last 30 days"). A bare "last week/month/year"
/// is a previous calendar period, handled by LAST_PERIOD below.
static NEWER: LazyLock<Regex> = re!(r"(?i)\b(?:(?:from|in|within|during|over)\s+)?(?:last|past)\s+(\d+)\s*(days?|weeks?|months?|years?)\b");
/// "last week", "last month", "last year": the previous calendar period.
static LAST_PERIOD: LazyLock<Regex> = re!(r"(?i)\b(?:(?:from|in|within|during|over)\s+)?(?:last|past)\s+(week|month|year)\b");
/// "newer than 2 weeks", "less than 3 days old": the same as "in the last 2 weeks".
static NEWER_THAN: LazyLock<Regex> = re!(
    r"(?i)\b(?:(?:newer|younger)\s+than\s+(\d+|a|an)\s*(days?|weeks?|months?|years?)(?:\s+old)?|(?:less\s+than|under)\s+(\d+|a|an)\s*(days?|weeks?|months?|years?)\s+old)\b"
);
/// "ending in .txt", "that end with .csv": an extension filter.
static ENDING: LazyLock<Regex> =
    re!(r"(?i)\b(?:ending|that\s+ends?|which\s+ends?|whose\s+names?\s+ends?)\s+(?:in|with)\s+\.([a-z0-9]{1,6})\b");
/// "since 3 days ago": the same as "in the last 3 days".
static SINCE_AGO: LazyLock<Regex> = re!(r"(?i)\bsince\s+(\d+|an?)\s*(days?|weeks?|months?|years?)\s+ago\b");
static DAY: LazyLock<Regex> =
    re!(r"(?i)\b(?:(?P<verb>from|taken|created|made|modified|added|downloaded)\s+)?(?P<day>today|yesterday)(?:'s)?\b");
/// "last modified", "last opened": the date a file was last changed. Read
/// before the dates so "last" isn't left behind as a stray word.
static LAST_VERB: LazyLock<Regex> =
    re!(r"(?i)(?P<prep>\b(?:in|from|to|into|inside|within|on|at)\s+)?\blast\s+(?:modified|edited|changed|updated|touched|opened|used)\b");
static MONTH: LazyLock<Regex> = re!(
    r"(?i)\b(?:(?P<verb>taken|created|made|modified|added|downloaded|saved|captured|recorded)\s+)?(?:(?:from|in|during|of|on)\s+(?:month\s+of\s+)?(january|february|march|april|may|june|july|august|september|october|november|december|jan|feb|mar|apr|jun|jul|aug|sept|sep|oct|nov|dec)\b(?:\s*,?\s*(?:of\s+)?((?:19|20)\d{2}))?|(january|february|march|april|may|june|july|august|september|october|november|december|jan|feb|mar|apr|jun|jul|aug|sept|sep|oct|nov|dec)\b\s*,?\s*(?:of\s+)?((?:19|20)\d{2}))"
);
/// "taken", "downloaded", "that were saved": how files came to be says
/// nothing about which ones, once the dates are read.
static PARTICIPLE: LazyLock<Regex> = re!(
    r"(?i)(?P<prep>\b(?:in|from|to|into|inside|within|on|at)\s+)?\b(?:(?:that|which)\s+were\s+|were\s+)?(?P<verb>taken|created|made|downloaded|saved|captured|added|modified|recorded|grabbed|snapped|received|arrived)\b"
);
/// "named", "containing", "that start with": the keyword before a name.
static NAME_KEYWORD: LazyLock<Regex> = re!(
    r"(?i)\b(?:named\s+like|called\s+like|named|called|labelled|labeled|containing|that\s+contains?|whose\s+names?\s+(?:contains?|includes?)|matching|with|that\s+starts?\s+with|starting\s+with|beginning\s+with|that\s+begins?\s+with|(?:whose\s+)?names?\s+(?:start|starts|begin|begins)\s+with|(?:whose\s+)?names?\s+(?:is|are)|that\s+(?:has|have)|which\s+(?:has|have)|has|have)\s+"
);
/// After a name: "in the name", which is filler.
static NAME_SUFFIX: LazyLock<Regex> = re!(r"(?i)^\s+(?:in\s+(?:the\s+|their\s+|its\s+)?(?:names?|titles?)|as\s+(?:the\s+)?name)\b");
static WORD: LazyLock<Regex> = re!(r"\S+");
/// Words that end an unquoted name: "files named budget from Downloads".
const NAME_STOP: &[&str] = &[
    "from",
    "in",
    "on",
    "inside",
    "within",
    "under",
    "to",
    "into",
    "older",
    "newer",
    "larger",
    "bigger",
    "smaller",
    "less",
    "more",
    "over",
    "under",
    "taken",
    "created",
    "made",
    "before",
    "after",
    "since",
    "until",
    "between",
    "last",
    "past",
    "today",
    "yesterday",
    "that",
    "which",
    "are",
    "is",
    "have",
    "has",
];
/// "screenshots I took", "PDFs that I've downloaded", "files we saved":
/// who made the files says nothing about which ones, so it's dropped.
static PREDICATE_LINK: LazyLock<Regex> = re!(
    r"(?i)\b(?:that|which)\s+(?:(?:has|have)\s+been\s+around(?:\s+for)?|comes?\s+in)\s+((?:since|before|after|older|newer|more|less|over|under|above|below)\b)"
);
static WITHIN_DAYS: LazyLock<Regex> = re!(r"(?i)\bwithin\s+(\d+)\s*(days?|weeks?|months?|years?)\b");

static FILTER_CLAUSE: LazyLock<Regex> = re!(
    r"(?i)\bif\s+(?:they're|they\s+are|it's|it\s+is)\s+((?:(?:larger|smaller|bigger|less|more|older|newer)\s+than|over|under|above|below)\b)"
);

static WHO_CLAUSE: LazyLock<Regex> = re!(
    r"(?i)\b(?:that\s+|which\s+)?(?:i|i've|i\s+have|i'd|we|we've)\s+(?:have\s+|just\s+|recently\s+)?(?:took|taken|take|made|make|downloaded|download|saved|save|created|got|gotten|received|captured|grabbed|added|recorded|exported|scanned|snapped)\b"
);

/// A month spelled out in full: "October", not "Oct" or "marketing".
pub(crate) fn full_month(name: &str) -> Option<u32> {
    const MONTHS: [&str; 12] =
        ["january", "february", "march", "april", "may", "june", "july", "august", "september", "october", "november", "december"];
    let n = name.to_ascii_lowercase();
    MONTHS.iter().position(|m| *m == n).map(|i| i as u32 + 1)
}

/// Words before a type that describe the files rather than name them.
const NOT_A_NAME: &[&str] = &[
    "other",
    "some",
    "both",
    "same",
    "remaining",
    "extra",
    "unused",
    "random",
    "misc",
    "various",
    "loose",
    "stray",
    "your",
    "our",
    "his",
    "her",
    "their",
    "its",
    "my",
    "these",
    "those",
    "such",
    "certain",
    "few",
    "many",
    "more",
    "most",
    "only",
    "just",
    "also",
    "even",
    "then",
    "now",
    "today",
    "yesterday",
    "tomorrow",
    "weekly",
    "daily",
    "monthly",
    "yearly",
    "every",
    "each",
    "any",
    "all",
    "no",
    "unwanted",
    "useless",
    "junk",
    "dupe",
    "dupes",
    "copied",
    "downloaded",
    "saved",
    "shared",
    "sent",
    "received",
    "deleted",
    "edited",
    "opened",
    "huge",
    "massive",
    "giant",
    "heavy",
    "light",
    "empty",
];

pub(super) fn starts_with_non_name_word(syntax: &str) -> bool {
    syntax.split_whitespace().next().is_some_and(|word| NOT_A_NAME.contains(&word.to_ascii_lowercase().as_str()))
}

fn month_number(name: &str) -> Option<u32> {
    const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
    let n = name.to_ascii_lowercase();
    MONTHS.iter().position(|m| n.starts_with(m)).map(|i| i as u32 + 1)
}

fn to_mb(n: f64, unit: Option<&str>) -> f64 {
    match unit.map(|u| u.to_ascii_lowercase()) {
        Some(u) if u.starts_with('k') => n / 1024.0,
        Some(u) if u.starts_with('g') => n * 1024.0,
        Some(u) if u.starts_with('t') => n * 1024.0 * 1024.0,
        _ => n,
    }
}

/// Days in a count of days, weeks, months, or years. `None` when the count is
/// too large to hold, so "older than 99999999999 years" is refused, not read as
/// one year.
fn to_days(n: &str, unit: &str) -> Option<u32> {
    let n: u32 = match n.to_ascii_lowercase().as_str() {
        "a" | "an" | "" => 1,
        other => other.parse().ok()?,
    };
    let per = match unit.to_ascii_lowercase().trim_end_matches('s') {
        "week" => 7,
        "month" => 30,
        "year" => 365,
        _ => 1,
    };
    n.checked_mul(per)
}

/// The previous calendar week (Mon–Sun), month, or year, as the first day of
/// that period and the first day after it. Unlike a numbered "last 30 days",
/// these follow the calendar rather than a rolling window.
fn previous_period(unit: &str, today: NaiveDate) -> Option<(NaiveDate, NaiveDate)> {
    use chrono::Datelike;
    match unit.to_ascii_lowercase().as_str() {
        "week" => {
            let this_monday = today - Duration::days(i64::from(today.weekday().num_days_from_monday()));
            Some((this_monday - Duration::days(7), this_monday))
        }
        "month" => {
            let this_first = NaiveDate::from_ymd_opt(today.year(), today.month(), 1)?;
            let (year, month) = if today.month() == 1 { (today.year() - 1, 12) } else { (today.year(), today.month() - 1) };
            let start = NaiveDate::from_ymd_opt(year, month, 1)?;
            Some((start, this_first))
        }
        "year" => Some((NaiveDate::from_ymd_opt(today.year() - 1, 1, 1)?, NaiveDate::from_ymd_opt(today.year(), 1, 1)?)),
        _ => None,
    }
}

/// Removes every match of `re` from `s`, handing each match's captures to `f`.
/// When `f` returns `None` the match is refused: `s` is left as it was, and the
/// caller refuses the whole command rather than drop the phrase unread.
pub(super) fn take(s: &mut String, re: &Regex, mut f: impl FnMut(&regex::Captures) -> Option<()>) -> Option<()> {
    let ranges = quoted_ranges(s).ok()?;
    let mut out = String::new();
    let mut last = 0;
    for caps in re.captures_iter(s) {
        let m = caps.get(0)?;
        if overlaps_quote(&ranges, m.start(), m.end()) {
            continue;
        }
        f(&caps)?;
        out.push_str(&s[last..m.start()]);
        out.push(' ');
        last = m.end();
    }
    out.push_str(&s[last..]);
    *s = SPACES.replace_all(out.trim(), " ").to_string();
    Some(())
}

/// Reads a size number, where "a", "an", and "one" mean 1.
fn size_number(s: &str) -> f64 {
    match s.to_ascii_lowercase().as_str() {
        "a" | "an" | "one" => 1.0,
        n => n.parse().unwrap_or(0.0),
    }
}

/// Takes the name after "named", "containing", "that start with" and the like:
/// one quoted phrase, or the words up to the next stop word. Records it on `f`
/// and removes it from `s`. `None` when the keyword has no name after it, or
/// when a bare "with" names nothing.
fn take_name(s: &mut String, f: &mut Filter) -> Option<()> {
    let ranges = quoted_ranges(s).ok()?;
    let Some(m) = NAME_KEYWORD.find_iter(s).find(|m| !overlaps_quote(&ranges, m.start(), m.end())) else { return Some(()) };
    let (start, kw_end) = (m.start(), m.end());
    let keyword = m.as_str().trim().to_lowercase();
    let rest = &s[kw_end..];
    let label = if rest.get(..5).is_some_and(|s| s.eq_ignore_ascii_case("word ")) { 5 } else { 0 };
    let (value, used, in_name) = name_value(&rest[label..]);
    let used = used + label;
    if value.is_empty() {
        return None;
    }
    if matches!(keyword.as_str(), "has" | "have") && !in_name {
        return None;
    }
    if keyword == "with" && !in_name {
        // "Mom with Dad.pdf" is one file name; "with budget" alone names nothing.
        return has_extension(&value).then_some(());
    }
    if keyword.contains("start") || keyword.contains("begin") {
        f.name_starts_with = Some(value);
    } else {
        f.name_contains = Some(value);
    }
    s.replace_range(start..kw_end + used, " ");
    Some(())
}

/// The name at the start of `rest`: its text, how many bytes it covers
/// (including a trailing "in the name"), and whether "in the name" followed it.
fn name_value(rest: &str) -> (String, usize, bool) {
    let lead = rest.len() - rest.trim_start().len();
    let t = &rest[lead..];
    if let Some(q) = t.chars().next().filter(|c| *c == '"' || *c == '\'')
        && let Some(close) = t[1..].find(q)
    {
        let end = lead + close + 2;
        let suffix = name_suffix_len(&rest[end..]);
        return (t[1..close + 1].to_string(), end + suffix, suffix > 0);
    }
    let mut words: Vec<(&str, usize)> = Vec::new();
    for m in WORD.find_iter(rest) {
        if NAME_STOP.contains(&m.as_str().to_lowercase().as_str()) {
            break;
        }
        words.push((m.as_str(), m.end()));
    }
    // "and" and "or" end a name unless it is one file: "Terms and Conditions.pdf"
    // has an extension after the "and", while "notes.txt and todo.txt" already
    // ended one file before it, and "budget and invoice" names nothing.
    let mut cut = words.len();
    for (i, (word, _)) in words.iter().enumerate() {
        if matches!(word.to_ascii_lowercase().as_str(), "and" | "or") {
            let named_before = words[..i].iter().any(|(w, _)| has_extension(w));
            let named_after = words[i + 1..].iter().any(|(w, _)| has_extension(w));
            if named_before || !named_after {
                cut = i;
                break;
            }
        }
    }
    words.truncate(cut);
    let end = words.last().map_or(0, |(_, e)| *e);
    let value = words.iter().map(|(w, _)| *w).collect::<Vec<_>>().join(" ");
    let suffix = name_suffix_len(&rest[end..]);
    (value, end + suffix, suffix > 0)
}

fn name_suffix_len(rest: &str) -> usize {
    NAME_SUFFIX.find(rest).map_or(0, |m| m.end())
}

/// Pulls size, age, date, and name filters out of a phrase. Returns the filter
/// and what is left of the phrase, or `None` when the phrase names something
/// Voxi cannot read: a day that does not exist, an age too large to hold, or a
/// second "today" or "yesterday".
fn extract_filters(phrase: &str) -> Option<(Filter, String)> {
    let mut f = Filter::default();
    let mut s = map_unquoted(phrase.trim(), |part| FILTER_CLAUSE.replace_all(part, "$1").to_string());
    s = map_unquoted(&s, |part| PREDICATE_LINK.replace_all(part, "$1").to_string());
    // A verb naming another date than "modified" ("that I created",
    // "downloaded"): such a command can't also read the modified date.
    let mut other_verb = false;
    let mut last_verb = false;
    take(&mut s, &WHO_CLAUSE, |_| {
        other_verb = true;
        Some(())
    })?;
    // Before names: "that end with .tmp" is an extension, not a name "with .tmp".
    take(&mut s, &ENDING, |c| set_once(&mut f.ext, vec![c[1].to_ascii_lowercase()]))?;
    take_name(&mut s, &mut f)?;
    // Ages before sizes: "over 30 days" must not read as a size.
    take(&mut s, &LAST_VERB, |c| {
        // "in Last Modified" names a folder, not a date: refuse rather than drop it.
        if c.name("prep").is_some() {
            return None;
        }
        last_verb = true;
        note_date_field(&mut f.date_field, Some(DateField::Modified))
    })?;
    take(&mut s, &OLDER, |c| {
        note_date_field(&mut f.date_field, c.name("verb").map(|_| DateField::Modified))?;
        set_once(&mut f.older_than_days, to_days(&c["n"], &c["unit"])?)
    })?;
    take(&mut s, &SINCE_AGO, |c| {
        let days = to_days(&c[1], &c[2])?;
        if days == 0 {
            return None;
        }
        set_once(&mut f.newer_than_days, days)
    })?;
    take(&mut s, &NEWER_THAN, |c| {
        let (n, unit) = match c.get(1) {
            Some(n) => (n.as_str(), &c[2]),
            None => (&c[3], &c[4]),
        };
        let days = to_days(n, unit)?;
        if days == 0 {
            return None;
        }
        set_once(&mut f.newer_than_days, days)
    })?;
    take(&mut s, &WITHIN_DAYS, |c| {
        let days = to_days(&c[1], &c[2])?;
        if days == 0 {
            return None;
        }
        set_once(&mut f.newer_than_days, days)
    })?;
    take(&mut s, &LAST_PERIOD, |c| {
        let (start, end) = previous_period(&c[1], dates::today())?;
        set_once(&mut f.since, start)?;
        set_once(&mut f.before, end)
    })?;
    take(&mut s, &NEWER, |c| {
        let days = to_days(&c[1], &c[2])?;
        if days == 0 {
            return None;
        }
        set_once(&mut f.newer_than_days, days)
    })?;
    dates::extract(&mut s, &mut f)?;
    take(&mut s, &DAY, |c| {
        // "from yesterday or today" names two days. Refuse it, rather than keep the last.
        if f.day.is_some() {
            return None;
        }
        if let Some(v) = c.name("verb") {
            other_verb |= other_date_verb(v.as_str());
            note_date_field(&mut f.date_field, verb_field(v.as_str()))?;
        }
        f.day = Some(if c["day"].eq_ignore_ascii_case("today") { DayRef::Today } else { DayRef::Yesterday });
        Some(())
    })?;
    take(&mut s, &MONTH, |c| {
        if let Some(v) = c.name("verb") {
            other_verb |= other_date_verb(v.as_str());
            note_date_field(&mut f.date_field, verb_field(v.as_str()))?;
        }
        set_once(&mut f.month, month_number(c.get(2).or(c.get(4)).map_or("", |m| m.as_str()))?)?;
        f.year = c.get(3).or(c.get(5)).and_then(|y| y.as_str().parse().ok());
        Some(())
    })?;
    take(&mut s, &PARTICIPLE, |c| {
        // "in Modified" names a folder, not a date: refuse rather than drop it.
        if c.name("prep").is_some() {
            return None;
        }
        other_verb |= other_date_verb(&c["verb"]);
        note_date_field(&mut f.date_field, verb_field(&c["verb"]))
    })?;
    s = BUT_SIZE.replace_all(&s, "$1").to_string();
    // Read directional bounds first: in "over 9 MB and under 2 MB", "and
    // under" belongs to the second bound, not the suffix form "9 MB and under".
    take(&mut s, &SIZE_LARGER, |c| set_once(&mut f.larger_than_mb, to_mb(size_number(&c[1]), Some(c.get(2)?.as_str()))))?;
    take(&mut s, &SIZE_SMALLER, |c| set_once(&mut f.smaller_than_mb, to_mb(size_number(&c[1]), Some(c.get(2)?.as_str()))))?;
    take(&mut s, &SIZE_OR_MORE, |c| set_once(&mut f.larger_than_mb, to_mb(size_number(&c[1]), Some(c.get(2)?.as_str()))))?;
    take(&mut s, &SIZE_OR_LESS, |c| set_once(&mut f.smaller_than_mb, to_mb(size_number(&c[1]), Some(c.get(2)?.as_str()))))?;
    take(&mut s, &BETWEEN_SIZE, |c| {
        let first_unit = c.get(2).or(c.get(4))?.as_str();
        let second_unit = c.get(4).or(c.get(2))?.as_str();
        set_once(&mut f.larger_than_mb, to_mb(size_number(&c[1]), Some(first_unit)))?;
        set_once(&mut f.smaller_than_mb, to_mb(size_number(&c[3]), Some(second_unit)))?;
        Some(())
    })?;
    // Only "modified" changes which date is read; "created" is the default
    // and is kept only long enough to refuse a command naming both.
    if f.date_field == Some(DateField::Created) {
        f.date_field = None;
    }
    if f.date_field == Some(DateField::Modified) {
        let clauses = date_clauses(&f);
        // One filter reads one date, so "created this year and modified
        // today" or "downloaded in March and modified last week" is refused
        // rather than read entirely by the modified date. "Modified" must
        // come with a date: "PDFs modified in Downloads" has none (except a
        // bare leading month like "November PDFs modified", which
        // `parse_source` fills in after `extract_filters`).
        if other_verb || clauses > 1 || (clauses == 0 && (last_verb || !has_bare_month_type(&s))) {
            return None;
        }
    }
    filters_consistent(&f).then_some((f, s))
}

/// Read explicit vocabulary qualifiers independently of the command verb.
pub(crate) fn vocab_qualifiers(text: &str) -> Option<(Filter, String)> {
    let (text, subfolders) = super::split_subfolders(text);
    let (mut filter, rest) = extract_filters(&text)?;
    filter.include_subfolders = subfolders != super::Subfolders::None;
    filter.only_subfolders = subfolders == super::Subfolders::Only;
    Some((filter, rest))
}

/// True when unquoted `s` has a bare full month directly before a type word
/// ("November PDFs"), which `parse_source` turns into a month filter.
fn has_bare_month_type(s: &str) -> bool {
    let Some(unquoted) = unquoted_text(s) else { return false };
    let words: Vec<&str> = unquoted.split_whitespace().collect();
    words.windows(2).any(|w| full_month(w[0]).is_some() && type_word(w[1]).is_some())
}

/// How many separate date clauses a filter holds. A range ("since March",
/// "between June 1 and June 9") counts once.
fn date_clauses(f: &Filter) -> usize {
    [f.older_than_days.is_some(), f.newer_than_days.is_some(), f.day.is_some(), f.month.is_some(), f.since.is_some() || f.before.is_some()]
        .into_iter()
        .filter(|&b| b)
        .count()
}

/// A verb that names a date other than the last change. "From" only
/// introduces a date, so it names none.
fn other_date_verb(verb: &str) -> bool {
    !matches!(verb.to_ascii_lowercase().as_str(), "modified" | "from")
}

/// The date a verb names: "modified" is the last change, "created" the
/// creation date. Other verbs ("taken", "downloaded") leave the default.
fn verb_field(verb: &str) -> Option<DateField> {
    match verb.to_ascii_lowercase().as_str() {
        "modified" => Some(DateField::Modified),
        "created" => Some(DateField::Created),
        _ => None,
    }
}

/// Records which date the command reads. One command naming both dates
/// ("created in March and modified last week") is refused rather than
/// guessed, since one filter reads only one date.
fn note_date_field(slot: &mut Option<DateField>, field: Option<DateField>) -> Option<()> {
    match (*slot, field) {
        (_, None) => Some(()),
        (Some(a), Some(b)) if a != b => None,
        (_, Some(b)) => {
            *slot = Some(b);
            Some(())
        }
    }
}

/// A failed filter validation is a terminal error, rather than an opportunity
/// for fallback to discard an impossible date, contradictory bound or value.
/// Called only after ordinary parsing and verb correction have both failed.
pub(super) fn invalid_filters(text: &str) -> bool {
    extract_filters(text).is_none()
}

/// Check that all requested bounds can hold at once, without discarding any.
fn filters_consistent(f: &Filter) -> bool {
    if f.larger_than_mb.is_some_and(|n| !n.is_finite() || n < 0.0)
        || f.smaller_than_mb.is_some_and(|n| !n.is_finite() || n <= 0.0)
        || f.larger_than_mb.zip(f.smaller_than_mb).is_some_and(|(a, b)| a >= b)
        || f.older_than_days.zip(f.newer_than_days).is_some_and(|(a, b)| a >= b)
    {
        return false;
    }
    let today = dates::today();
    let mut start = f.since.unwrap_or(NaiveDate::MIN);
    let mut end = f.before.unwrap_or(NaiveDate::MAX);
    if let Some(day) = f.day {
        let Some(day) = (match day {
            DayRef::Today => Some(today),
            DayRef::Yesterday => today.pred_opt(),
        }) else {
            return false;
        };
        start = start.max(day);
        let Some(next) = day.succ_opt() else { return false };
        end = end.min(next);
    }
    if let Some(month) = f.month {
        let year = crate::plan::month_year(month, f.year, today);
        let Some(first) = NaiveDate::from_ymd_opt(year, month, 1) else { return false };
        let Some(next) = (if month == 12 { NaiveDate::from_ymd_opt(year + 1, 1, 1) } else { NaiveDate::from_ymd_opt(year, month + 1, 1) })
        else {
            return false;
        };
        start = start.max(first);
        end = end.min(next);
    }
    if let Some(days) = f.older_than_days {
        let Some(day) = today.checked_sub_signed(Duration::days(i64::from(days))).and_then(|d| d.succ_opt()) else { return false };
        end = end.min(day);
    }
    if let Some(days) = f.newer_than_days {
        let Some(day) = today.checked_sub_signed(Duration::days(i64::from(days))) else { return false };
        start = start.max(day);
    }
    start < end
}

const EXT_WORDS: &[&str] = &[
    "heic", "heif", "png", "jpg", "jpeg", "gif", "webp", "tiff", "svg", "mov", "mp4", "csv", "txt", "docx", "doc", "xlsx", "pptx", "key",
    "pages", "numbers", "md", "rtf", "mp3", "wav", "dmg", "pkg", "mkv", "avi", "m4v", "webm", "psd", "flac", "m4a", "stl", "json", "html",
    "htm", "xml", "css", "js",
];

/// Maps the head of a subject phrase ("screenshots", "HEIC images", "files")
/// to a type and extension filter. None means it isn't a type word.
pub fn type_word(head: &str) -> Option<(FileType, Option<Vec<String>>)> {
    let h = head.trim().trim_start_matches('.').to_ascii_lowercase();
    // "music files", "photo files" and the like name the type, not a folder
    // called "music" containing generic files. Try the bare type first.
    let stem = h.strip_suffix(" files").or_else(|| h.strip_suffix(" file")).unwrap_or(&h);
    if stem != h
        && let Some(found) = type_word(stem)
    {
        return Some(found);
    }
    let t = match h.as_str() {
        "" | "files" | "file" | "everything" | "anything" | "items" | "stuff" | "things" => FileType::Files,
        "screenshots" | "screenshot" | "screen shots" | "screenshot files" | "screenshots files" | "screen shot files"
        // Casual names for the same thing.
        | "screenies" | "screenie" | "screengrabs" | "screengrab" | "screen grabs" | "screen grab" | "screencaps"
        | "screencap" | "screen caps" | "screen cap" | "screen captures" | "screen capture" => FileType::Screenshots,
        "images" | "image" | "image files" | "pictures" | "picture" | "photos" | "photo" | "pics" | "pic" => FileType::Images,
        "pdfs" | "pdf" | "pdf files" | "pdf documents" | "documents of type pdf" | "files of type pdf" => FileType::Pdfs,
        "videos" | "video" | "video files" | "movies" | "movie" | "screen recordings"
        | "vids" | "vid" | "clips" | "clip" | "footage" => FileType::Videos,
        "documents" | "document" | "docs" | "document files" => FileType::Documents,
        "archives" | "archive" | "archive files" | "zips" | "zip" | "zip files" | "compressed files" => FileType::Archives,
        "installers" | "installer" | "installer files" | "disk images" => FileType::Installers,
        "audio" | "audio files" | "music" | "songs" | "song" => FileType::Audio,
        _ => {
            let word = h
                .trim_end_matches(" files")
                .trim_end_matches(" images")
                .trim_end_matches(" photos")
                .trim_end_matches(" pictures")
                .trim_end_matches(" documents")
                .trim_end_matches(" docs")
                .trim_end_matches(" videos")
                .trim_end_matches(" movies")
                .trim_end_matches(" clips")
                .trim_end_matches(" file");
            let word = word.strip_prefix('.').unwrap_or(word);
            if let Some((_, exts)) = WORD_TYPES.iter().find(|(w, _)| word == *w || word.strip_suffix('s') == Some(*w)) {
                return Some((FileType::Files, Some(exts.iter().map(|e| e.to_string()).collect())));
            }
            if matches!(word, "dmg" | "dmgs" | "dmg file" | "dmg files") {
                return Some((FileType::Files, Some(vec!["dmg".into()])));
            }
            let single = EXT_WORDS
                .iter()
                .find(|e| word == **e || word.strip_suffix('s') == Some(**e) || word.strip_suffix("'s") == Some(**e))?;
            let exts = match *single {
                "jpg" | "jpeg" => vec!["jpg".into(), "jpeg".into()],
                "heic" | "heif" => vec!["heic".into(), "heif".into()],
                "html" | "htm" => vec!["html".into(), "htm".into()],
                other => vec![other.to_string()],
            };
            return Some((FileType::Files, Some(exts)));
        }
    };
    Some((t, None))
}

/// Words for whole families of extensions: "spreadsheets", "text files".
const WORD_TYPES: &[(&str, &[&str])] = &[
    ("word", &["doc", "docx"]),
    ("spreadsheet", &["xlsx", "xls", "csv", "numbers"]),
    ("presentation", &["pptx", "ppt", "key"]),
    ("text", &["txt"]),
    ("raw", &["raw", "cr2", "nef", "arw", "dng"]),
    ("excel", &["xlsx", "xls"]),
    ("powerpoint", &["pptx", "ppt"]),
    ("photoshop", &["psd"]),
];

pub const KNOWN_FOLDERS: &[&str] =
    &["desktop", "downloads", "download", "documents", "document", "pictures", "picture", "screenshots", "screenshot"];

/// Levenshtein distance, cut off once it passes `limit` (2 here).
fn within_edit_distance(a: &str, b: &str, limit: usize) -> bool {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.len().abs_diff(b.len()) > limit {
        return false;
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, cb) in b.iter().enumerate() {
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + usize::from(ca != cb));
        }
        if *cur.iter().min().unwrap() > limit {
            return false;
        }
        prev = cur;
    }
    prev[b.len()] <= limit
}

/// The four standard folders, with a small typo tolerance for dictation
/// ("donwloads" -> downloads). Arbitrary names are never corrected this way.
pub fn known_folder(name: &str) -> Option<&'static str> {
    const STANDARD: &[&str] = &["downloads", "desktop", "documents", "pictures"];
    let key = name.trim().trim_start_matches(['~', '/']).trim_end_matches('/').to_ascii_lowercase();
    if let Some(f) = STANDARD.iter().find(|f| **f == key) {
        return Some(f);
    }
    // "download" and the other supported singular spellings are already
    // folders; they are not typos to be rewritten.
    if KNOWN_FOLDERS.iter().any(|f| *f == key) {
        return None;
    }
    if key.chars().count() < 4 {
        return None;
    }
    STANDARD.iter().copied().find(|f| within_edit_distance(&key, f, 2))
}

/// Parses a subject phrase into a single named item or a filtered set.
pub fn parse_source(phrase: &str) -> Option<Source> {
    let parsed = parse_source_inner(phrase)?;
    if let Source::Set { filter, .. } = &parsed
        && filter.date_field == Some(DateField::Modified)
        && date_clauses(filter) == 0
    {
        return None;
    }
    Some(parsed)
}

fn parse_source_inner(phrase: &str) -> Option<Source> {
    static LOCATED: LazyLock<Regex> = re!(
        r"(?i)\s+(?:(?:that|which)\s+)?(?:(?:are|is)\s+)?(?:located|sitting|stored|kept|lying|living|knocking\s+about)\s+(?:around\s+)?(in|inside|within|under|on)\s+"
    );
    static NAMED_IN_FOLDER: LazyLock<Regex> = re!(r"(?i)^(file|folder)\s+(?:in|from|inside|within|under)\s+(.+)$");
    static FOLDER_BEFORE_ITEM: LazyLock<Regex> = re!(r"(?i)^(\S+)\s+(file|folder)\s+(.+)$");
    static NAMED_FILE_PATH: LazyLock<Regex> =
        re!(r"(?i)^(?:file\s+(?:(?:named|called)\s+)?)?(.+?\.[a-z0-9]{1,8})(?:\s+(?:in|from|on|inside|within|under)\s+(.+))?$");
    let prepared = map_unquoted(phrase, |part| LOCATED.replace_all(part, " $1 ").to_string());
    let phrase = prepared.as_str();
    let phrase = phrase.trim();
    if phrase.is_empty() {
        return None;
    }
    quoted_ranges(phrase).ok()?;
    if quoted(phrase) {
        let name = clean_name(phrase);
        return (!name.is_empty()).then_some(Source::item(&name));
    }
    // A possessive folder can qualify a filtered set ("Downloads' scan
    // images"). A literal filename such as "King's report.pdf" stays an item.
    if let Some((owner, rest)) = phrase.split_once(' ')
        && let Some(folder) = owner.strip_suffix("'s").or_else(|| owner.strip_suffix("'"))
        && !bad_destination(folder)
        && !NOT_A_NAME.contains(&folder.to_ascii_lowercase().as_str())
        && !vague(rest)
    {
        // "Downloads' scan images": the possessive owner supplies the folder,
        // so a qualifier before a plural type is unambiguous here even though
        // the same words alone ("unread PDFs") are refused.
        if let Some((word, noun)) = rest.rsplit_once(' ')
            && !word.contains(' ')
            && let Some((kind, exts)) = type_word(noun)
            && word.chars().all(|c| c.is_ascii_alphabetic())
            && !vague(word)
            && !NOT_A_NAME.contains(&word.to_ascii_lowercase().as_str())
        {
            return Some(Source::Set {
                folder: Some(folder.to_string()),
                filter: Filter { file_type: Some(kind), ext: exts, name_contains: Some(word.to_string()), ..Default::default() },
            });
        }
        if let Some(Source::Set { filter, folder: None }) = parse_source(rest) {
            return Some(Source::Set { filter, folder: Some(folder.to_string()) });
        }
    }
    if let Some(c) = NAMED_IN_FOLDER.captures(phrase)
        && let Some((folder, name)) = split_arguments(&c[2], &["called", "named"])
    {
        let name = clean_name(name);
        if name.is_empty() || vague(&name) || bad_destination(folder) {
            return None;
        }
        if c[1].eq_ignore_ascii_case("file") && !has_extension(&name) {
            return None;
        }
        return Some(Source::Item { name, folder: Some(clean_name(folder)) });
    }
    if let Some(c) = FOLDER_BEFORE_ITEM.captures(phrase)
        && (c[1].contains('/') || KNOWN_FOLDERS.contains(&c[1].to_ascii_lowercase().as_str()))
        && !UNREAD_FILTER.is_match(&unquoted_text(&c[3])?)
    {
        let name = clean_item(&c[3]);
        if name.is_empty() || vague(&name) || bad_destination(&c[1]) {
            return None;
        }
        return Some(Source::Item { name, folder: Some(clean_name(&c[1])) });
    }
    if NAME_VALUE_REFUSED.is_match(phrase) {
        return None;
    }
    // The extension ends an explicit filename; words such as "from Monday"
    // within it must not become a date filter or a second source folder.
    if let Some(c) = NAMED_FILE_PATH.captures(phrase) {
        let name = c[1].trim();
        let head = name.split_whitespace().next().unwrap_or("");
        if !(type_word(head).is_some()
            || ["folder", "in", "from", "on", "inside", "within", "under"].contains(&head.to_ascii_lowercase().as_str())
            || name.contains(['"', '\'', '*'])
            || name.starts_with('?')
            || name.contains(" ?")
            || vague(name)
            || excludes(name))
        {
            let folder = c.get(2).map(|m| m.as_str());
            if folder.is_none_or(|f| {
                !bad_destination(f)
                    && unquoted_text(f).is_some_and(|s| {
                        !UNREAD_FILTER.is_match(&s)
                            && !TIME_WORDS.is_match(&s)
                            && !TIME_WORDS.is_match(&format!("from {s}"))
                            && !dates::starts_calendar_date(s.trim())
                    })
            }) {
                return Some(Source::Item { name: name.into(), folder: folder.map(clean_name) });
            }
        }
    }
    let (mut filter, rest) = extract_filters(phrase)?;
    // Inspect connectors before tidy_subject removes dangling words. An "or"
    // left after supported forms ("9 MB or more", "on or before") names a
    // disjunction, which cannot be replaced with a single intersection filter.
    if unquoted_text(&rest)?.split_whitespace().any(|w| w.eq_ignore_ascii_case("or")) {
        return None;
    }
    if filter.name_contains.as_deref().is_some_and(|n| n.contains(['*', '?'])) {
        return None;
    }
    let rest = tidy_subject(&rest, filter.is_narrowing());
    let syntax = unquoted_text(&rest)?;
    if excludes(&rest) || TIME_WORDS.is_match(&syntax) || (!has_extension(&syntax) && UNREAD_FILTER.is_match(&syntax)) {
        return None;
    }
    let ranges = quoted_ranges(&rest).ok()?;
    let prepositions = ["from", "in", "on", "inside", "within", "under"];
    let has_scope = WORD.find_iter(&rest).any(|word| {
        prepositions.iter().any(|p| word.as_str().eq_ignore_ascii_case(p)) && !overlaps_quote(&ranges, word.start(), word.end())
    });
    let (head, folder) = if has_scope {
        let (head, folder) = split_arguments(&rest, &prepositions)?;
        let folder = tidy_subject(folder, filter.is_narrowing());
        if bad_destination(&folder) {
            return None;
        }
        (tidy_subject(head, filter.is_narrowing()), Some(clean_name(&folder)))
    } else {
        (rest.trim().to_string(), None)
    };
    if head.is_empty() || head.eq_ignore_ascii_case("size") {
        return None;
    }
    if quoted(&head) && !filter.is_narrowing() {
        let name = clean_name(&head);
        return (!name.is_empty()).then_some(Source::Item { name, folder });
    }
    // A quoted word followed by a type is an explicit name filter. Quoting
    // only the word differs from quoting the entire literal item name.
    static QUOTED_TYPE: LazyLock<Regex> = re!(r#"^("[^"]+"|'[^']+')\s+(.+)$"#);
    if let Some(c) = QUOTED_TYPE.captures(&head)
        && let Some((kind, extensions)) = type_word(&c[2])
    {
        if filter.name_contains.is_some() || filter.name_starts_with.is_some() || filter.ext.is_some() {
            return None;
        }
        filter.file_type = Some(kind);
        filter.ext = extensions;
        filter.name_contains = Some(clean_name(&c[1]));
        return Some(Source::Set { folder, filter });
    }
    if type_word(&head).is_none() && vague(&head) {
        return None;
    }
    if head.eq_ignore_ascii_case("file") && !filter.is_narrowing() {
        return None;
    }
    // "the file called passport.pdf" is one file. A type word that contradicts
    // its extension ("photos named report.pdf") or another filter is refused.
    if let Some(name) = filter.name_contains.clone().filter(|n| has_extension(n)) {
        let other = Filter { name_contains: None, ..filter.clone() };
        return (type_fits(&head, &name) && !other.is_narrowing()).then_some(Source::Item { name, folder });
    }
    // "Pictures folder" names the folder, the same as "Pictures".
    if let Some(stem) = head.strip_suffix(" folder").or_else(|| head.strip_suffix(" Folder"))
        && folder.is_none()
        && KNOWN_FOLDERS.contains(&stem.trim().to_ascii_lowercase().as_str())
    {
        filter.file_type.get_or_insert(FileType::Files);
        return Some(Source::Set { folder: Some(stem.trim().to_string()), filter });
    }
    // "Desktop screenshots": a real folder word, then a type. "music" and
    // "movies" are types too, so "music files" must reach `type_word` instead.
    if let Some(c) = FOLDER_PREFIX.captures(&head)
        && folder.is_none()
        && KNOWN_FOLDERS.contains(&c[1].to_ascii_lowercase().as_str())
        && let Some((t, ext)) = type_word(&c[2])
    {
        filter.file_type = Some(t);
        filter.ext = ext;
        return Some(Source::Set { folder: Some(c[1].to_string()), filter });
    }
    let narrowed = filter.is_narrowing();

    if let Some((folder_name, noun)) = head.rsplit_once(' ')
        && folder_name.contains('/')
        && let Some((kind, extensions)) = type_word(noun)
    {
        if folder.is_some() || bad_destination(folder_name) {
            return None;
        }
        filter.file_type = Some(kind);
        filter.ext = extensions;
        return Some(Source::Set { folder: Some(clean_name(folder_name)), filter });
    }

    if !has_extension(&head) && !head.contains('/') {
        if let Some((t, ext)) = type_word(&head) {
            // "Documents" and "Pictures" are folders as well as types. With no
            // other folder given, a capitalized one names the folder.
            let is_folder_name = folder.is_none()
                && KNOWN_FOLDERS.contains(&head.to_ascii_lowercase().as_str())
                && head.starts_with(|c: char| c.is_uppercase());
            if !is_folder_name {
                filter.file_type = Some(t);
                filter.ext = match (ext, filter.ext.take()) {
                    // "files ending in .txt": the ending narrows the type.
                    (None, Some(ending)) if ending.iter().all(|e| t.accepts_ext(e)) => Some(ending),
                    (None, Some(_)) => return None,
                    (Some(by_type), Some(ending)) => {
                        let both: Vec<String> = by_type.into_iter().filter(|e| ending.contains(e)).collect();
                        if both.is_empty() {
                            return None;
                        }
                        Some(both)
                    }
                    (ext, None) => ext,
                };
                if head.is_empty() && folder.is_none() && !narrowed {
                    return None;
                }
                return Some(Source::Set { folder, filter });
            }
        }
        // One word before a type: "Downloads' PDFs" names the folder, "October
        // screenshots" the month, and "scan PDFs" a word in the name. A
        // capitalized or singular phrase ("Holiday photos", "Claude dmg") stays a name.
        if let Some((word, noun)) = head.rsplit_once(' ')
            && !word.contains(' ')
            && let Some((t, ext)) = type_word(noun)
            && filter.ext.is_none()
        {
            let possessive = word.strip_suffix("'s").or_else(|| word.strip_suffix('\''));
            let bare = possessive.unwrap_or(word);
            let mut f = filter.clone();
            f.file_type = Some(t);
            f.ext = ext;
            if let Some(m) = full_month(bare) {
                // "November PDFs modified last week" names two dates for one field.
                if f.month.is_some() || (f.date_field == Some(DateField::Modified) && date_clauses(&f) > 0) {
                    return None;
                }
                f.month = Some(m);
                return Some(Source::Set { folder, filter: f });
            }
            if possessive.is_some() {
                if folder.is_some() || bad_destination(bare) {
                    return None;
                }
                return Some(Source::Set { folder: Some(bare.to_string()), filter: f });
            }
            // A bare lowercase qualifier before a plural type ("unread PDFs",
            // "awl PDFs", "up PDFs") is not a supported name filter: turning
            // it into `nameContains` would silently change the target of a
            // move/copy/trash/rename. Refuse it instead of guessing.
            if noun.ends_with(['s', 'S'])
                && !noun.eq_ignore_ascii_case("files")
                && bare.starts_with(|c: char| c.is_lowercase())
                && bare.chars().all(|c| c.is_ascii_alphabetic())
                && f.name_contains.is_none()
                && f.name_starts_with.is_none()
            {
                return None;
            }
        }
        // "Aeroguard files" names a group, like "files containing Aeroguard".
        // Known types above still win ("zip files"), and vague descriptions
        // such as "recent files" must not become filename filters.
        if let Some((name, noun)) = head.rsplit_once(' ')
            && noun.eq_ignore_ascii_case("files")
            && !vague(&head)
            && !name.contains(['*', '?'])
        {
            let name = clean_name(name);
            if name.is_empty() || vague(&name) || filter.name_contains.is_some() || filter.name_starts_with.is_some() {
                return None;
            }
            filter.file_type = Some(FileType::Files);
            filter.name_contains = Some(name);
            return Some(Source::Set { folder, filter });
        }
        let folder_name = known_folder(&head);
        let known = folder_name.is_some() || KNOWN_FOLDERS.contains(&head.to_ascii_lowercase().as_str());
        if folder.is_none() && (narrowed || known) {
            // An unknown phrase with filters names a folder only when it is one word.
            if !known && head.contains(' ') {
                return None;
            }
            filter.file_type = Some(FileType::Files);
            // Keep the user's spelling for a real folder; only rewrite an
            // actual typo to the canonical lowercase name.
            let name = match folder_name {
                Some(corrected) if !KNOWN_FOLDERS.contains(&head.to_ascii_lowercase().as_str()) => corrected.to_string(),
                _ => clean_name(&head),
            };
            return Some(Source::Set { folder: Some(name), filter });
        }
    }
    // Filters with no known type or folder have nothing to apply to. Refuse
    // rather than drop them, so "mp4 videos older than a year" never becomes a
    // plain item named "mp4 videos".
    if narrowed {
        return None;
    }
    let name = clean_item(&head);
    if name.is_empty() || vague(&name) || super::selection::whole(&name) {
        return None;
    }
    Some(Source::Item { name, folder })
}

/// The subject of a command that needs a set of files, such as "how many PDFs"
/// or "what files did I download". A single named item is refused there.
pub fn set_source(phrase: &str) -> Option<Source> {
    match parse_source(phrase)? {
        source @ Source::Set { .. } => Some(source),
        Source::Item { .. } => None,
    }
}

/// Subjects that point at "it", "them", or "the newest one", or at a size
/// nobody can check ("big files"). Voxi refuses these rather than guess.
/// Names with an extension and paths are left alone.
fn vague(name: &str) -> bool {
    if has_extension(name) || name.contains('/') {
        return false;
    }
    const VAGUE: &[&str] = &[
        "it",
        "them",
        "they",
        "those",
        "these",
        "that",
        "this",
        "one",
        "ones",
        "stuff",
        "things",
        "something",
        // "delete the original" / "move the copy" point at an earlier step's
        // item; without a clean binding they must be refused, never searched.
        "original",
        "copy",
        "anything",
        "last",
        "previous",
        "first",
        "second",
        "third",
        "fourth",
        "fifth",
        "sixth",
        "seventh",
        "eighth",
        "ninth",
        "tenth",
        "newest",
        "latest",
        "oldest",
        "biggest",
        "largest",
        "smallest",
        "recent",
        "recently",
        "duplicates",
        "duplicate",
        "thing",
        "you",
        "we",
        "mess",
        // These require a judgment about the contents, not a filename match.
        "junk",
        "rubbish",
        "useless",
        "unimportant",
        "unneeded",
        "unwanted",
        "unnecessary",
        "rest",
        "whatever",
    ];
    const SIZES: &[&str] = &[
        "big",
        "bigger",
        "biggest",
        "large",
        "huge",
        "small",
        "tiny",
        "old",
        "older",
        "new",
        "recent",
        "heavy",
        "little",
        "chunky",
        "enormous",
        "bulky",
        "heavyweight",
        "teeny",
        "random",
        "important",
        "unused",
        "temporary",
        "temp",
        "big-ish",
        "large-ish",
        "old-ish",
        "important-ish",
        "not-so-big",
        "not-so-important",
        "not-important",
        "huge-looking",
    ];
    const NOUNS: &[&str] = &[
        "files",
        "file",
        "photos",
        "pictures",
        "screenshots",
        "documents",
        "docs",
        "pdfs",
        "images",
        "videos",
        "downloads",
        "screenies",
        "vids",
        "clips",
        "zips",
        "archives",
        "folders",
        "items",
        "bits",
        "pics",
        "docs",
    ];
    let words: Vec<String> = name.to_lowercase().split_whitespace().map(str::to_string).collect();
    // A name made only of size words, or of "1" (which is "one" once normalized,
    // as in "old one"), says no particular file.
    let only_sizes = !words.is_empty() && words.iter().all(|w| SIZES.contains(&w.as_str()) || w.as_str() == "1");
    let ordinal = words.iter().any(|w| {
        ["st", "nd", "rd", "th"]
            .iter()
            .any(|suffix| w.strip_suffix(suffix).is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit())))
    });
    words.iter().any(|w| VAGUE.contains(&w.as_str()))
        || ordinal
        || only_sizes
        || (words.first().is_some_and(|w| matches!(w.as_str(), "everything" | "anything"))
            && words.iter().skip(1).any(|w| SIZES.contains(&w.as_str())))
        || (words.iter().any(|w| SIZES.contains(&w.as_str())) && words.last().is_some_and(|w| NOUNS.contains(&w.as_str())))
}

/// Words a subject is left with once its dates, sizes, and names are cut out,
/// and that name nothing: "PDFs from" is "PDFs", "files that are" is "files",
/// and "did" in "files did yesterday" goes too. Only when there are filters, so
/// a plain name such as "Plan A" is left alone.
fn tidy_subject(s: &str, narrowed: bool) -> String {
    if !narrowed || s.split_whitespace().any(has_extension) {
        return s.trim().to_string();
    }
    // "PDFs and in Documents": a connector left between two removed filters.
    let s = CONNECTOR_BEFORE_PREP.replace_all(s.trim(), " $1");
    const AUX: &[&str] = &["did", "does", "do", "are", "were", "is"];
    const DANGLING: &[&str] = &[
        "from", "of", "on", "in", "to", "into", "onward", "onwards", "and", "or", "that", "which", "that's", "before", "after", "since",
        "until", "by", "with", "the", "a", "an", "up", "only",
    ];
    const DANGLING_PAIRS: &[&str] = &[
        "that are",
        "that is",
        "that were",
        "which are",
        "which is",
        "that has",
        "that have",
        "start of",
        "beginning of",
        "end of",
        "and later",
        "or later",
        "and up",
    ];
    let mut words: Vec<&str> = s.split_whitespace().filter(|w| !AUX.contains(&w.to_ascii_lowercase().as_str())).collect();
    loop {
        let n = words.len();
        let pair = (n >= 2).then(|| format!("{} {}", words[n - 2], words[n - 1]).to_ascii_lowercase());
        if pair.is_some_and(|p| DANGLING_PAIRS.contains(&p.as_str())) {
            words.truncate(n - 2);
        } else if n >= 1 && DANGLING.contains(&words[n - 1].to_ascii_lowercase().as_str()) {
            words.truncate(n - 1);
        } else {
            break;
        }
    }
    words.join(" ").trim_end_matches(',').trim().to_string()
}

/// Whether a file name's extension fits the type word beside it: "the video
/// called intro.mov" fits, "photos named report.pdf" does not. A word that names
/// no type fits any name.
fn type_fits(head: &str, name: &str) -> bool {
    let Some((t, exts)) = type_word(head) else { return true };
    let ext = name.rsplit_once('.').map_or("", |(_, e)| e).to_ascii_lowercase();
    match exts {
        Some(list) => list.contains(&ext),
        None => t.accepts_ext(&ext),
    }
}

/// A destination that is more than a folder name: "Documents and Pictures",
/// "folders by year", "a new folder called Shots", "Finance folder inside
/// Documents". Refused, not created as a folder with that name.
pub fn bad_destination(to: &str) -> bool {
    if quoted(to) {
        return clean_name(to).is_empty();
    }
    vague(to) || bad_destination_syntax(to)
}

fn bad_destination_syntax(to: &str) -> bool {
    let lower = to.to_lowercase();
    to.trim().is_empty()
        || ["the", "a", "an", "in", "on", "from", "to", "into", "file", "folder", "before", "after", "since", "until", "size"]
            .contains(&lower.trim())
        || excludes(to)
        || [" by ", " called ", " inside ", " within "].iter().any(|word| lower.contains(word))
        || destination_has_filter_tail(to)
}

static POST_DEST_FILTER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:(?:(?:that|which)\s+were\s+)?(?:last\s+)?(?:modified|created|taken|edited|changed|updated|downloaded|saved|added)\s+(?:(?:after|before|prior\s+to|earlier\s+than|later\s+than|on\s+or\s+before|on\s+or\s+after|since|until|till|through|thru|up\s+to|within|from|in|on|during|older\s+than|newer\s+than|more\s+than|less\s+than|over|under|between)\s+)?(?:\d|a\b|an\b|last\b|past\b|this\b|today\b|yesterday\b|(?:january|february|march|april|may|june|july|august|september|october|november|december|jan|feb|mar|apr|jun|jul|aug|sept|sep|oct|nov|dec)\b|(?:monday|tuesday|wednesday|thursday|friday|saturday|sunday)\b)|not\s+(?:opened|modified|touched|used|edited|changed|updated)\s+in\s+(?:\d|a\b|an\b)|(?:after|before|since|until|within|from|older\s+than|newer\s+than|larger\s+than|smaller\s+than|bigger\s+than|less\s+than|more\s+than|over|under|above|below|at\s+least|at\s+most|up\s+to|between)\s+(?:\d|a\b|an\b|last\b|past\b|today\b|yesterday\b|[a-z]+\s+\d))",
    )
    .unwrap()
});

/// A filter left after a move/copy destination must never become part of a
/// folder name. Quoted destinations remain literal by construction.
pub(super) fn destination_has_filter_tail(to: &str) -> bool {
    let Some(unquoted) = unquoted_text(to) else { return true };
    POST_DEST_FILTER.is_match(&unquoted)
}

pub(super) fn has_filter_after_destination(command: &str) -> bool {
    let Some((verb, rest)) = command.split_once(char::is_whitespace) else { return false };
    if !["move", "copy", "duplicate", "put", "send", "drop", "transfer", "shift", "relocate", "stash", "store", "file"]
        .iter()
        .any(|v| verb.eq_ignore_ascii_case(v))
    {
        return false;
    }
    split_arguments(rest, &["to", "into"]).is_some_and(|(_, destination)| destination_has_filter_tail(destination))
}

pub(super) fn split_destination_filter(destination: &str) -> Option<(&str, &str)> {
    let unquoted = unquoted_text(destination)?;
    let m = POST_DEST_FILTER.find(&unquoted)?;
    let split = m.start();
    if split == 0 || !destination.is_char_boundary(split) {
        return None;
    }
    Some((destination[..split].trim_end(), destination[split..].trim_start()))
}

/// Words that join two things or mean "all but": "PDFs and images",
/// "everything except PDFs". Voxi does one thing per command.
fn excludes(s: &str) -> bool {
    let Some(text) = unquoted_text(s) else { return true };
    let lower = text.to_lowercase();
    lower.split_whitespace().any(|w| matches!(w, "and" | "or" | "but" | "except" | "excluding" | "not" | "without" | "then"))
        || lower.contains("other than")
        || lower.contains("apart from")
        || ["files bar ", "documents bar ", "photos bar ", "images bar ", "everything bar "].iter().any(|s| lower.contains(s))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subjective_filters_need_a_literal_name_or_measurable_bounds() {
        for command in [
            "delete junk in Downloads",
            "move heavy videos to Movies",
            "copy important docs to Backup",
            "delete unused files in Desktop",
            "move random photos to Pictures",
        ] {
            assert!(crate::parse::parse(command).is_err(), "{command}");
        }
        for command in [
            "move 'heavy videos' to Movies",
            "copy important.docx to Backup",
            "list files named junk in Downloads",
            "move videos larger than 100 MB to Movies",
        ] {
            assert!(crate::parse::parse(command).is_ok(), "{command}");
        }
    }

    #[test]
    fn directional_size_bounds_keep_their_meaning() {
        for command in [
            "list photos over 9 MB and under 2 MB",
            "copy files over 2 GB and under 100 MB to Backup",
            "list files at least 500 MB and below 20 MB",
            "list files over 9 MB and under 9 MB",
        ] {
            assert!(crate::parse::parse(command).is_err(), "{command}");
        }
        for phrase in ["files over 2 MB and under 9 MB", "files between 2 MB and 9 MB"] {
            let Source::Set { filter, .. } = parse_source(phrase).unwrap() else { panic!("{phrase}") };
            assert_eq!(filter.larger_than_mb, Some(2.0));
            assert_eq!(filter.smaller_than_mb, Some(9.0));
        }
        let Source::Set { filter, .. } = parse_source("files 9 MB and under").unwrap() else { panic!() };
        assert_eq!(filter.smaller_than_mb, Some(9.0));
        assert_eq!(filter.larger_than_mb, None);
    }

    #[test]
    fn normalize_strips_dictation_noise() {
        assert_eq!(normalize("Please move the report.pdf to Documents."), "move report.pdf to Documents");
        assert_eq!(normalize("Hey Voxi, can you move all PDFs from Downloads to Documents?"), "move PDFs from Downloads to Documents");
        assert_eq!(normalize("convert photo dot heic to png"), "convert photo.heic to png");
        assert_eq!(normalize("list files from the last seven days"), "list files from last 7 days");
    }

    #[test]
    fn casual_type_words() {
        for word in ["screenies", "screenie", "screen grabs", "screengrabs", "screencaps", "screen captures"] {
            assert_eq!(type_word(word), Some((FileType::Screenshots, None)), "{word}");
        }
        for word in ["vids", "vid", "clips", "footage"] {
            assert_eq!(type_word(word), Some((FileType::Videos, None)), "{word}");
        }
    }

    #[test]
    fn subject_with_filters_and_folder() {
        let s = parse_source("files larger than 100 MB from Downloads").unwrap();
        assert_eq!(
            s,
            Source::set(Some("Downloads"), Filter { file_type: Some(FileType::Files), larger_than_mb: Some(100.0), ..Default::default() })
        );
    }

    #[test]
    fn bare_folder_with_filter_is_a_folder() {
        let s = parse_source("Downloads older than 90 days").unwrap();
        assert_eq!(
            s,
            Source::set(Some("Downloads"), Filter { file_type: Some(FileType::Files), older_than_days: Some(90), ..Default::default() })
        );
    }

    #[test]
    fn named_plural_files_are_a_filtered_set() {
        assert_eq!(
            parse_source("Aeroguard files from Downloads"),
            Some(Source::set(
                Some("Downloads"),
                Filter { file_type: Some(FileType::Files), name_contains: Some("Aeroguard".into()), ..Default::default() }
            ))
        );
        assert_eq!(
            parse_source("Aeroguard file from Downloads"),
            Some(Source::Item { name: "Aeroguard".into(), folder: Some("Downloads".into()) })
        );
        assert_eq!(parse_source("\"Aeroguard files\""), Some(Source::item("Aeroguard files")));
        assert_eq!(parse_source("recent files"), None);
        assert_eq!(parse_source("\"\" files"), None);
        assert_eq!(parse_source("Aeroguard files named invoice"), None);
    }

    #[test]
    fn single_file_with_extension() {
        assert_eq!(parse_source("report.pdf").unwrap(), Source::item("report.pdf"));
    }

    #[test]
    fn filters_leave_no_stray_words_in_the_subject() {
        assert_eq!(tidy_subject("PDFs from", true), "PDFs");
        assert_eq!(tidy_subject("files that are", true), "files");
        assert_eq!(tidy_subject("files did", true), "files");
        assert_eq!(tidy_subject("Downloads that's", true), "Downloads");
        assert_eq!(tidy_subject("Plan A", false), "Plan A", "a plain name is left alone");
        assert_eq!(tidy_subject("report.pdf from", true), "report.pdf from", "a file name is left alone");
    }

    #[test]
    fn a_name_keyword_needs_a_name() {
        assert_eq!(parse_source("files named in Downloads"), None);
        assert_eq!(parse_source("files with budget"), None, "a bare 'with' names nothing");
    }

    #[test]
    fn with_inside_a_file_name_stays_in_the_name() {
        assert_eq!(parse_source("Mom with Dad.pdf"), Some(Source::item("Mom with Dad.pdf")));
        assert_eq!(
            parse_source("files with budget in the name"),
            Some(Source::set(
                None,
                Filter { file_type: Some(FileType::Files), name_contains: Some("budget".into()), ..Default::default() }
            ))
        );
    }

    #[test]
    fn a_type_word_is_not_dropped_for_a_file_name() {
        assert_eq!(parse_source("photos named report.pdf"), None);
        assert_eq!(parse_source("file called passport.pdf"), Some(Source::item("passport.pdf")));
    }

    #[test]
    fn an_age_too_large_to_hold_is_refused() {
        assert_eq!(to_days("99999999999", "years"), None);
        assert_eq!(to_days("2", "weeks"), Some(14));
        assert_eq!(to_days("a", "month"), Some(30));
    }

    #[test]
    fn a_second_day_word_is_refused() {
        assert_eq!(parse_source("screenshots from yesterday or today"), None);
    }

    #[test]
    fn vague_subjects_are_refused_but_real_names_are_not() {
        for vague in ["big", "old 1", "old one", "them", "recent files", "last", "last file", "previous file"] {
            assert_eq!(parse_source(vague), None, "{vague}");
        }
        for name in ["Report 1", "Plan A"] {
            assert_eq!(parse_source(name), Some(Source::item(name)), "{name}");
        }
    }

    #[test]
    fn a_type_word_must_fit_the_file_name() {
        assert_eq!(parse_source("video called intro.mov"), Some(Source::item("intro.mov")));
        assert_eq!(parse_source("photos named report.pdf"), None);
    }

    #[test]
    fn and_joins_a_name_only_when_it_is_one_file() {
        assert_eq!(parse_source("file called Terms and Conditions.pdf"), Some(Source::item("Terms and Conditions.pdf")));
        assert_eq!(parse_source("files named budget and invoice"), None);
        assert_eq!(parse_source("file called notes.txt and todo.txt"), None, "two files, not one name");
    }

    #[test]
    fn a_connector_before_a_folder_goes_once_a_filter_is_gone() {
        assert_eq!(tidy_subject("PDFs and in Documents", true), "PDFs in Documents");
        assert_eq!(tidy_subject("PDFs and in Documents", false), "PDFs and in Documents", "without filters nothing is removed");
    }

    #[test]
    fn named_like_names_what_follows_like() {
        assert_eq!(
            parse_source("files named like invoice"),
            Some(Source::set(
                None,
                Filter { file_type: Some(FileType::Files), name_contains: Some("invoice".into()), ..Default::default() }
            ))
        );
    }

    #[test]
    fn a_question_needs_a_set_of_files() {
        assert_eq!(set_source("report.pdf"), None);
        assert!(set_source("PDFs").is_some());
    }
}
