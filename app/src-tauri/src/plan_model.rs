//! Native structured-plan interpretation for the explicitly enabled dev model.
//! This validates the model's protocol and literal integrity, not its semantics.
use crate::model_slot::{get_or_load, load_from_env};
use crate::{
    model::{FileType, Filter, Intent, Source},
    parse, scheduler,
};
use chrono::{DateTime, Local};
use regex::Regex;
use serde_json::Value;
use std::{
    collections::HashSet,
    path::{Component, Path},
    sync::{LazyLock, Mutex},
};
use voxi_tiny_native::NativeRewriter;

// Only a successfully loaded model is cached. A failed load is retried on the
// next call instead of being remembered forever.
static MODEL: LazyLock<Mutex<Option<NativeRewriter>>> = LazyLock::new(|| Mutex::new(None));
static ALIAS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*~\s*(\d+)\s*~\s*$").unwrap());
static EMBEDDED_ALIAS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"~\s*\d+\s*~").unwrap());

pub struct Interpreted {
    pub intent: Intent,
    pub when: Option<scheduler::When>,
}

pub fn enabled() -> bool {
    std::env::var_os("VOXI_PLAN_MODEL_DIR").is_some()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoutingMode {
    Fallback,
    Legacy,
}

impl RoutingMode {
    pub fn active() -> Self {
        Self::from_value(std::env::var("VOXI_MODEL_ROUTING").ok().as_deref())
    }

    fn from_value(value: Option<&str>) -> Self {
        if value.is_some_and(|value| ["legacy", "0", "false", "off"].iter().any(|alias| alias.eq_ignore_ascii_case(value.trim()))) {
            Self::Legacy
        } else {
            Self::Fallback
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fallback => "fallback",
            Self::Legacy => "legacy",
        }
    }
}

/// Whole-word, case-insensitive search in an already-lowercased haystack.
/// Boundaries are word characters (alphanumeric or `_`), so `rm` won't match
/// inside `arm` and `del` won't match inside `delet`.
fn contains_word(lower: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let needle = needle.to_lowercase();
    let boundary = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric() && c != '_');
    let mut from = 0;
    while let Some(offset) = lower[from..].find(&needle) {
        let start = from + offset;
        let end = start + needle.len();
        if boundary(lower[..start].chars().next_back()) && boundary(lower[end..].chars().next()) {
            return true;
        }
        from = start + lower[start..].chars().next().unwrap().len_utf8();
    }
    false
}

/// Byte ranges of quoted spans in `text`, with their unescaped values.
fn quoted_spans(text: &str) -> Result<Vec<(usize, usize, String)>, String> {
    let mut chars = text.char_indices().peekable();
    let mut spans = Vec::new();
    while let Some((start, ch)) = chars.next() {
        let closing = match ch {
            '"' => '"',
            '“' => '”',
            '‘' => '’',
            '\'' if start == 0 || text[..start].ends_with(char::is_whitespace) => '\'',
            _ => continue,
        };
        let mut end = None;
        while let Some((index, next)) = chars.next() {
            if ch == '"' && next == '\\' {
                chars.next();
                continue;
            }
            if next == closing {
                // A bare apostrophe inside a name ("King's Papers") is not
                // a close unless a boundary follows it.
                if closing == '\'' {
                    let after = index + next.len_utf8();
                    if text[after..].chars().next().is_some_and(|c| !c.is_whitespace() && !",.;:!?)".contains(c)) {
                        continue;
                    }
                }
                end = Some(index + next.len_utf8());
                break;
            }
        }
        let end = end.ok_or("Close the quotation marks first.")?;
        let value = if ch == '"' {
            // Bind the raw span; escapes other than \" are literal text.
            text[start + ch.len_utf8()..end - closing.len_utf8()].replace("\\\"", "\"")
        } else {
            text[start + ch.len_utf8()..end - closing.len_utf8()].to_string()
        };
        spans.push((start, end, value));
    }
    Ok(spans)
}

pub fn eligible(classified: Result<&Intent, parse::ParseFailure>) -> bool {
    match classified {
        Err(parse::ParseFailure::GrammarMiss) => true,
        Err(parse::ParseFailure::HardRefusal(_)) => false,
        Ok(
            Intent::CreateFolders { .. }
            | Intent::Move { .. }
            | Intent::Copy { .. }
            | Intent::Rename { .. }
            | Intent::Trash { .. }
            | Intent::Chain { .. },
        ) => true,
        Ok(_) => false,
    }
}

/// Compile the model schedule using the same instant as the caller's scheduler.
pub fn interpret_at(text: &str, cancelled: impl Fn() -> bool, now: DateTime<Local>) -> Result<Option<Interpreted>, String> {
    let prepared = Prepared::new(text)?;
    if cancelled() {
        return Err("Search cancelled.".into());
    }
    let raw = {
        let mut slot = MODEL.lock().map_err(|_| "The model worker is unavailable.".to_string())?;
        if cancelled() {
            return Err("Search cancelled.".into());
        }
        let model = get_or_load(&mut slot, || {
            load_from_env("VOXI_PLAN_MODEL_DIR", "plan model", voxi_tiny_native::PLAN_PACKAGE_ID, NativeRewriter::load_plan)
        })?;
        if cancelled() {
            return Err("Search cancelled.".into());
        }
        model.rewrite(&prepared.input).map_err(|e| e.to_string())?
    };
    if cancelled() {
        return Err("Search cancelled.".into());
    }
    eprintln!("Voxi: structured plan inference completed");
    prepared.finish(&raw, text, now)
}

/// A name the model typed itself (not a quoted binding) must still appear as a
/// whole word or phrase in what the user wrote, ignoring case.
fn literal_in_text(needle: &str, text: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    contains_word(&text.to_lowercase(), needle)
}

/// Recover the exact spelling of a validated literal from the user’s text.
fn original_spelling(value: &str, original: &str) -> Option<String> {
    let folded = value.to_lowercase();
    if folded.is_empty() {
        return None;
    }
    let boundary = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric() && c != '_');
    // Prefer an exact spelling when another word differs only in case,
    // such as the file type and folder in "copy documents from Documents".
    if original
        .match_indices(value)
        .any(|(start, word)| boundary(original[..start].chars().next_back()) && boundary(original[start + word.len()..].chars().next()))
    {
        return Some(value.to_string());
    }
    let mut lower = String::with_capacity(original.len());
    let mut orig_at: Vec<Option<usize>> = Vec::with_capacity(original.len() + 1);
    for (orig_byte, ch) in original.char_indices() {
        orig_at.push(Some(orig_byte));
        let before = lower.len();
        for lc in ch.to_lowercase() {
            lower.push(lc);
        }
        for _ in 1..(lower.len() - before) {
            orig_at.push(None);
        }
    }
    orig_at.push(Some(original.len()));

    let mut from = 0;
    while let Some(offset) = lower[from..].find(&folded) {
        let start = from + offset;
        let end = start + folded.len();
        if let (Some(orig_start), Some(orig_end)) = (orig_at[start], orig_at[end])
            && boundary(original[..orig_start].chars().next_back())
            && boundary(original[orig_end..].chars().next())
        {
            return Some(original[orig_start..orig_end].to_string());
        }
        from = start + lower[start..].chars().next().map_or(1, char::len_utf8);
    }
    None
}

pub(crate) struct Prepared {
    input: String,
    bindings: Vec<(String, String)>,
}
impl Prepared {
    pub(crate) fn new(text: &str) -> Result<Self, String> {
        if text.len() > 16_384 {
            return Err("That command is too long.".into());
        }
        let spans = quoted_spans(text)?;
        let mut input = String::new();
        let mut bindings: Vec<(String, String)> = Vec::new();
        let (mut end, mut number) = (0, 0);
        for (start, stop, value) in spans {
            let alias = match bindings.iter().find(|(_, existing)| *existing == value) {
                Some((alias, _)) => alias.clone(),
                None => {
                    while text.contains(&format!("~{number}~")) {
                        number += 1;
                    }
                    let alias = format!("~{number}~");
                    number += 1;
                    bindings.push((alias.clone(), value));
                    alias
                }
            };
            input.push_str(&text[end..start]);
            input.push_str(&serde_json::to_string(&alias).unwrap());
            end = stop;
        }
        input.push_str(&text[end..]);
        Ok(Self { input, bindings })
    }

    fn literal(&self, value: &Value, used: &mut HashSet<String>, original: &str) -> Result<String, String> {
        let value = value.as_str().ok_or("The model returned an invalid name.")?;
        let restored = if let Some(caps) = ALIAS.captures(value) {
            let alias = format!("~{}~", &caps[1]);
            let (_, original) = self.bindings.iter().find(|(key, _)| *key == alias).ok_or("The model invented a name reference.")?;
            used.insert(alias);
            original.clone()
        } else {
            if EMBEDDED_ALIAS.is_match(value) {
                return Err("The model changed a name reference.".into());
            }
            if !literal_in_text(value, original) {
                return Err("The model changed a name you typed.".into());
            }
            original_spelling(value, original).ok_or_else(|| "The model changed a name you typed.".to_string())?
        };
        if restored.trim().is_empty()
            || restored.chars().count() > 256
            || restored.chars().any(char::is_control)
            || restored.contains('\\')
            || Path::new(&restored).components().any(|part| part == Component::ParentDir)
        {
            return Err("The model returned an invalid name.".into());
        }
        Ok(restored)
    }

    fn folder(&self, value: &Value, folders: &[Option<String>], used: &mut HashSet<String>, original: &str) -> Result<String, String> {
        let Some(reference) = value.as_array() else {
            return self.literal(value, used, original);
        };
        let [tag, index] = reference.as_slice() else {
            return Err("Invalid model folder reference.".into());
        };
        let index = index
            .as_u64()
            .and_then(|index| usize::try_from(index).ok())
            .filter(|_| tag == "ref")
            .ok_or("Invalid model folder reference.")?;
        folders.get(index).and_then(Clone::clone).ok_or_else(|| "The model referenced a folder that hasn't been created.".into())
    }

    fn filter(&self, kind: &Value, value: Option<&Value>, used: &mut HashSet<String>, original: &str) -> Result<Filter, String> {
        let mut filter = Filter { file_type: Some(file_type(kind)?), ..Default::default() };
        let Some(value) = value else { return Ok(filter) };
        let fields = value.as_object().ok_or("The model returned invalid filters.")?;
        for (key, value) in fields {
            let invalid = || format!("The model returned an invalid {key} filter.");
            match key.as_str() {
                "older_than_days" => {
                    filter.older_than_days =
                        Some(value.as_u64().and_then(|n| u32::try_from(n).ok()).filter(|&n| n > 0).ok_or_else(invalid)?);
                }
                "larger_than_mb" => {
                    filter.larger_than_mb = Some(value.as_f64().filter(|n| n.is_finite() && *n > 0.0).ok_or_else(invalid)?);
                }
                "ext" => {
                    let values = value.as_array().map_or_else(|| std::slice::from_ref(value), Vec::as_slice);
                    if values.is_empty() {
                        return Err(invalid());
                    }
                    let extensions = values
                        .iter()
                        .map(|v| {
                            v.as_str()
                                .map(|ext| ext.trim().trim_matches('.'))
                                .filter(|ext| !ext.is_empty() && ext.bytes().all(|c| c.is_ascii_alphanumeric()))
                                .map(str::to_ascii_lowercase)
                                .ok_or_else(invalid)
                        })
                        .collect::<Result<_, _>>()?;
                    filter.ext = Some(extensions);
                }
                "name_contains" => filter.name_contains = Some(self.literal(value, used, original)?),
                "include_subfolders" => filter.include_subfolders = value.as_bool().ok_or_else(invalid)?,
                "only_subfolders" => filter.only_subfolders = value.as_bool().ok_or_else(invalid)?,
                _ => return Err(format!("The model returned an unsupported filter: {key}.")),
            }
        }
        filter.include_subfolders |= filter.only_subfolders;
        Ok(filter)
    }

    pub(crate) fn finish(&self, raw: &str, original: &str, now: DateTime<Local>) -> Result<Option<Interpreted>, String> {
        if raw.trim() == "REFUSE" {
            return Ok(None);
        }
        let wire: Value = serde_json::from_str(raw).map_err(|_| "The model returned an incomplete plan. Try rephrasing.")?;
        let parts = wire.as_array().filter(|a| a.len() == 3 && a[0] == "plan").ok_or("The model returned an invalid plan.")?;
        let steps = parts[1].as_array().filter(|a| (1..=8).contains(&a.len())).ok_or("A model plan must have 1 to 8 steps.")?;
        let mut commands = Vec::new();
        let mut folders: Vec<Option<String>> = Vec::new();
        let mut used = HashSet::new();
        for step in steps {
            let s = step.as_array().ok_or("Invalid model step.")?;
            let op = s.first().and_then(Value::as_str).ok_or("Invalid model operation.")?;
            let mut lit = |index: usize| self.literal(&s[index], &mut used, original);
            let intent = match (op, s.len()) {
                ("mkdir", 3) => {
                    let name = lit(1)?;
                    if name.contains('/') || name == "." {
                        return Err("Invalid model folder name.".into());
                    }
                    Intent::CreateFolders { names: vec![name], parent: Some(lit(2)?) }
                }
                ("move" | "copy", 4 | 5) | ("trash", 3 | 4) => {
                    let folder = self.folder(&s[2], &folders, &mut used, original)?;
                    let filter_index = if op == "trash" { 3 } else { 4 };
                    let filter = self.filter(&s[1], s.get(filter_index), &mut used, original)?;
                    let src = Source::Set { folder: Some(folder), filter };
                    if op == "trash" {
                        Intent::Trash { src }
                    } else {
                        let to = self.folder(&s[3], &folders, &mut used, original)?.into();
                        if op == "move" { Intent::Move { src, to } } else { Intent::Copy { src, to } }
                    }
                }
                ("rename", 4) => Intent::Rename { src: Source::Item { name: lit(1)?, folder: Some(lit(2)?) }, new_name: lit(3)? },
                _ => return Err("The model requested an unsupported operation.".into()),
            };
            folders.push(match &intent {
                Intent::CreateFolders { names, parent: Some(parent) } => {
                    Some(Path::new(parent).join(&names[0]).to_string_lossy().into_owned())
                }
                _ => None,
            });
            commands.push(intent);
        }
        if used.len() != self.bindings.len() {
            return Err("The model omitted a quoted name. Try rephrasing.".into());
        }
        let intent = if commands.len() == 1 { commands.pop().unwrap() } else { Intent::Chain { commands } };
        let when = compile_schedule(&parts[2], &intent, original, now)?;
        Ok(Some(Interpreted { intent, when }))
    }
}

fn file_type(value: &Value) -> Result<FileType, String> {
    match value.as_str() {
        Some("pdfs") => Ok(FileType::Pdfs),
        Some("images") => Ok(FileType::Images),
        Some("videos") => Ok(FileType::Videos),
        Some("files") => Ok(FileType::Files),
        Some("documents") => Ok(FileType::Documents),
        Some("screenshots") => Ok(FileType::Screenshots),
        Some("archives") => Ok(FileType::Archives),
        Some("installers") => Ok(FileType::Installers),
        Some("audio") => Ok(FileType::Audio),
        _ => Err("The model returned an unsupported file type.".into()),
    }
}

fn compile_schedule(value: &Value, intent: &Intent, original: &str, now: DateTime<Local>) -> Result<Option<scheduler::When>, String> {
    if value.is_null() {
        return Ok(None);
    }
    let s = value.as_array().ok_or("Invalid model schedule.")?;
    let tag = s.first().and_then(Value::as_str).ok_or("Invalid model schedule.")?;
    let number = |v: &Value| v.as_u64().filter(|n| (1..=365).contains(n)).ok_or("Invalid model schedule interval.");
    let clock = |v: &Value| -> Result<String, String> {
        let raw = v.as_str().ok_or("Invalid model clock time.")?;
        if raw.len() != 5 || raw.as_bytes()[2] != b':' || !raw.bytes().enumerate().all(|(i, c)| i == 2 || c.is_ascii_digit()) {
            return Err("Invalid model clock time.".into());
        }
        if raw[..2].parse::<u32>().unwrap() > 23 || raw[3..].parse::<u32>().unwrap() > 59 {
            return Err("Invalid model clock time.".into());
        }
        Ok(raw.to_string())
    };
    // Only typed, validated model fields enter the scheduler's canonical forms.
    // User language is interpreted by the model, not rewritten by new patterns.
    let suffix = match (tag, s.len()) {
        ("repeat", 4) => {
            let n = number(&s[1])?;
            let unit = s[2].as_str().filter(|u| ["minutes", "hours", "days", "weeks"].contains(u)).ok_or("Invalid model repeat unit.")?;
            if unit == "minutes" && n < 15 {
                return Err("Repeat at most every 15 minutes.".into());
            }
            let mut suffix = format!("every {n} {unit}");
            if !s[3].is_null() {
                if !["days", "weeks"].contains(&unit) {
                    return Err("A clock time requires days or weeks.".into());
                }
                suffix.push_str(&format!(" at {}", clock(&s[3])?));
            }
            suffix
        }
        ("weekday", 3) => {
            let day = s[1]
                .as_str()
                .filter(|d| ["monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"].contains(d))
                .ok_or("Invalid model weekday.")?;
            format!("every {day} at {}", clock(&s[2])?)
        }
        ("after", 3) => {
            let n = number(&s[1])?;
            let unit = s[2].as_str().filter(|u| ["minutes", "hours"].contains(u)).ok_or("Invalid model delay unit.")?;
            format!("after {n} {unit}")
        }
        ("at", 3) => {
            let day = match s[2].as_str() {
                Some("next") => "",
                Some("tomorrow") => " tomorrow",
                _ => return Err("Invalid model date reference.".into()),
            };
            format!("at {}{day}", clock(&s[1])?)
        }
        _ => return Err("Unsupported model schedule.".into()),
    };
    let (_, mut when) = scheduler::extract_schedule(&format!("model-command {suffix}"), now)?;
    if let Some(rule) = when.as_mut().and_then(|w| w.rule.as_mut()) {
        rule.command = original.to_string();
        rule.model_intent = Some(intent.clone());
    }
    Ok(when)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voxi_model_routing_values() {
        for value in [None, Some("fallback"), Some("FALLBACK"), Some(""), Some("unknown")] {
            assert_eq!(RoutingMode::from_value(value), RoutingMode::Fallback);
        }
        for value in ["legacy", "LEGACY", "0", "FaLsE", " Off "] {
            assert_eq!(RoutingMode::from_value(Some(value)), RoutingMode::Legacy);
        }
    }

    #[test]
    fn quoted_values_restore_exactly_and_bad_references_refuse() {
        let text = "make \"資料 2028\" in Documents and move PDFs into it daily";
        let p = Prepared::new(text).unwrap();
        let raw = r#"["plan",[["mkdir","~ 0~ ","Documents"],["move","pdfs","Documents",["ref",0]]],["repeat",1,"days",null]]"#;
        let result = p.finish(raw, text, Local::now()).unwrap().unwrap();
        let Intent::Chain { commands } = &result.intent else { panic!() };
        assert!(matches!(&commands[0], Intent::CreateFolders { names, .. } if names == &["資料 2028"]));
        assert_eq!(result.when.unwrap().rule.unwrap().model_intent, Some(result.intent));
        for bad in [
            raw.replace("~ 0~ ", "invented"),
            raw.replace("~ 0~ ", "~9~"),
            raw.replace(r#"["ref",0]"#, r#"["ref",1]"#),
            raw.replace(r#""mkdir""#, r#""upload""#),
        ] {
            assert!(p.finish(&bad, text, Local::now()).is_err());
        }
    }
    #[test]
    fn model_literals_keep_the_users_spelling() {
        // The model writes "Downloads"; the user typed "downloads". Names come
        // from the user's words, so a planning cross-check must not read this
        // as a different command and refuse a repeating plan.
        let text = "create a folder in downloads called PDFS and move pdfs into it everyday";
        let p = Prepared::new(text).unwrap();
        let raw = r#"["plan",[["mkdir","PDFS","Downloads"],["move","pdfs","Downloads",["ref",0]]],["repeat",1,"days",null]]"#;
        let result = p.finish(raw, text, Local::now()).unwrap().unwrap();
        let Intent::Chain { commands } = &result.intent else { panic!() };
        assert!(
            matches!(&commands[0], Intent::CreateFolders { names, parent: Some(parent) } if names == &["PDFS"] && parent == "downloads")
        );
        assert!(
            matches!(&commands[1], Intent::Move { src: Source::Set { folder: Some(folder), .. }, to } if folder == "downloads" && to == "downloads/PDFS")
        );
        // A genuinely different name is still refused, not silently repaired.
        for invented in ["Other", "Documents"] {
            assert!(p.finish(&raw.replace("\"Downloads\"", &format!("\"{invented}\"")), text, Local::now()).is_err(), "{invented}");
        }
    }
    #[test]
    fn schema_checks_and_protocol_never_execute_or_repair_semantics() {
        let text = "copy PDFs from Downloads to Documents daily";
        let p = Prepared::new(text).unwrap();
        assert!(p.finish("REFUSE", text, Local::now()).unwrap().is_none());
        assert!(p.finish("not json", text, Local::now()).is_err());
        for schedule in [r#"["repeat",5,"minutes",null]"#, r#"["repeat",2,"hours","09:00"]"#, r#"["at","25:00","next"]"#] {
            assert!(p.finish(&format!(r#"["plan",[["copy","pdfs","Downloads","Documents"]],{schedule}]"#), text, Local::now()).is_err());
        }
    }
    fn eligible_text(text: &str) -> bool {
        let base = scheduler::extract_schedule(text, Local::now()).ok().map(|(base, _)| base);
        eligible(parse::parse_classified(base.as_deref().unwrap_or(text)).as_ref().map_err(|failure| *failure))
    }

    #[test]
    fn read_only_commands_and_explicit_unsupported_requests_keep_their_paths() {
        assert!(!eligible_text("undo last"));
        assert!(!eligible_text("list PDFs in Downloads"));
        assert!(!eligible_text("upload PDFs to Drive"));
        assert!(eligible_text("create a folder in downloads called PDFS and move pdfs into it everyday"));
    }
    #[test]
    fn changes_and_grammar_misses_are_eligible() {
        for text in [
            "move files larger than 100 MB from Downloads to External",
            "copy notes.txt to Desktop",
            "delete screenshots older than 30 days",
            "delet the last file",
        ] {
            assert!(eligible_text(text), "{text}");
        }
    }

    #[test]
    fn non_destructive_grammar_misses_and_quoted_names_stay_eligible() {
        // A miss with no destructive/outward verb remains eligible.
        assert!(matches!(parse::parse_classified("move the previous file to Documents"), Err(parse::ParseFailure::GrammarMiss)));
        assert!(eligible_text("move the previous file to Documents"));
        // A quoted name containing "delete" is not a command verb.
        let quoted = "move \"delete me.txt\" to the Finance folder inside Documents";
        assert!(matches!(parse::parse_classified(quoted), Err(parse::ParseFailure::GrammarMiss)));
        assert!(eligible_text(quoted));
        // "bin" inside a quoted name does not false-match either.
        let binned = "move \"bin folder\" to the Finance folder inside Documents";
        assert!(eligible_text(binned));
    }
    #[test]
    fn unquoted_literals_must_match_typed_text() {
        let text = "move PDFs from Downloads to Archive";
        let p = Prepared::new(text).unwrap();
        let good = r#"["plan",[["move","pdfs","Downloads","Archive"]],null]"#;
        assert!(p.finish(good, text, Local::now()).is_ok());
        // The model invented a destination and widened a typed folder name.
        for bad in [good.replace("\"Archive\"", "\"Backup\""), good.replace("\"Downloads\"", "\"Download\"")] {
            let error = p.finish(&bad, text, Local::now()).err().unwrap();
            assert_eq!(error, "The model changed a name you typed.");
        }
        assert!(literal_in_text("archive", text));
        assert!(!literal_in_text("archives", text));
    }
    #[test]
    fn original_spelling_handles_unicode_expansion_and_longer_needles() {
        assert_eq!(original_spelling("i\u{307}", "İ").as_deref(), Some("İ"));
        assert_eq!(original_spelling("longer", "hi"), None);
        assert_eq!(original_spelling("i", "İ"), None);
    }
    #[test]
    fn single_quotes_bind_through_inner_apostrophes() {
        let text = "move 'King's Papers' to Archive";
        let p = Prepared::new(text).unwrap();
        assert_eq!(p.bindings, vec![("~0~".into(), "King's Papers".into())]);
        assert!(p.input.contains("\"~0~\""));
        // A trailing possessive followed by punctuation still closes.
        let p = Prepared::new("move 'James's' papers to Archive").unwrap();
        assert_eq!(p.bindings, vec![("~0~".into(), "James's".into())]);
    }
    #[test]
    fn double_quoted_spans_bind_raw_text() {
        let p = Prepared::new(r#"move "a\nb.pdf" to Archive"#).unwrap();
        assert_eq!(p.bindings, vec![("~0~".into(), r"a\nb.pdf".into())]);
        // \" remains an escaped quote, but only that escape is unescaped.
        let p = Prepared::new(r#"move "say \"hi\".pdf" to Archive"#).unwrap();
        assert_eq!(p.bindings, vec![("~0~".into(), "say \"hi\".pdf".into())]);
        // An unmatched quote is still refused.
        assert!(Prepared::new(r#"move "unclosed to Archive"#).is_err());
    }
    #[test]
    #[ignore = "requires VOXI_PLAN_MODEL_DIR pointing to the native v4c package"]
    fn structured_model_native_infers_the_known_daily_plan() {
        let text = "create a folder in downloads called PDFS and move pdfs into it everyday";
        let result = interpret_at(text, || false, Local::now()).unwrap().unwrap();
        assert!(matches!(result.intent, Intent::Chain { ref commands } if commands.len() == 2));
        let rule = result.when.unwrap().rule.unwrap();
        assert_eq!(rule.every, 1);
        assert_eq!(rule.unit, scheduler::Unit::Days);
        assert!(rule.model_intent.is_some());
    }

    #[test]
    fn source_folder_references_require_an_earlier_mkdir() {
        let text = "create a folder in Downloads named test1 and move its content to Pictures";
        let prepared = Prepared::new(text).unwrap();
        let now = Local::now();
        let raw = r#"["plan",[["mkdir","test1","Downloads"],["move","files",["ref",0],"Pictures"],["copy","files",["ref",0],"Pictures"],["trash","pdfs",["ref",0]]],null]"#;
        let result = prepared.finish(raw, text, now).unwrap().unwrap();
        let Intent::Chain { commands } = result.intent else { panic!("expected a chain") };
        for step in &commands[1..] {
            assert!(matches!(step.source(), Some(Source::Set { folder: Some(folder), .. }) if folder == "Downloads/test1"));
        }
        for bad_ref in [r#"["ref",1]"#, r#"["ref",9]"#, r#"["ref",-1]"#, r#"["ref",0,0]"#, r#"["folder",0]"#, r#""Downloads/test1""#] {
            assert!(prepared.finish(&raw.replace(r#"["ref",0]"#, bad_ref), text, now).is_err(), "{bad_ref}");
        }
        let non_folder = raw.replace(r#"["ref",0]]],null]"#, r#"["ref",1]]],null]"#);
        assert!(prepared.finish(&non_folder, text, now).is_err());
    }

    #[test]
    fn transfer_and_trash_filters_decode_without_changing_existing_steps() {
        let text = r#"Move archives from Downloads to Documents and trash installers containing "Invoice" in Downloads"#;
        let prepared = Prepared::new(text).unwrap();
        let now = Local::now();
        let raw = r#"["plan",[["move","archives","Downloads","Documents",{"older_than_days":30,"larger_than_mb":2.5,"ext":[".ZIP","7z"],"include_subfolders":true}],["trash","installers","Downloads",{"name_contains":"~0~","ext":".DMG","include_subfolders":false,"only_subfolders":true}],["copy","audio","Downloads","Documents"]],null]"#;
        let result = prepared.finish(raw, text, now).unwrap().unwrap();
        let Intent::Chain { commands } = result.intent else { panic!("expected a chain") };
        let filter = |index: usize| {
            let Some(Source::Set { filter, .. }) = commands[index].source() else { panic!("expected a file set") };
            filter
        };
        assert_eq!(
            *filter(0),
            Filter {
                file_type: Some(FileType::Archives),
                older_than_days: Some(30),
                larger_than_mb: Some(2.5),
                ext: Some(vec!["zip".into(), "7z".into()]),
                include_subfolders: true,
                ..Default::default()
            }
        );
        assert_eq!(
            *filter(1),
            Filter {
                file_type: Some(FileType::Installers),
                name_contains: Some("Invoice".into()),
                ext: Some(vec!["dmg".into()]),
                include_subfolders: true,
                only_subfolders: true,
                ..Default::default()
            }
        );
        assert_eq!(*filter(2), Filter { file_type: Some(FileType::Audio), ..Default::default() });
    }

    #[test]
    fn invalid_filters_are_rejected() {
        let text = "Move files in Downloads to Desktop";
        let prepared = Prepared::new(text).unwrap();
        for bad in [
            "null",
            r#"{"unknown":true}"#,
            r#"{"older_than_days":0}"#,
            r#"{"older_than_days":4294967296}"#,
            r#"{"older_than_days":"30"}"#,
            r#"{"larger_than_mb":-0.5}"#,
            r#"{"larger_than_mb":1e999}"#,
            r#"{"ext":[]}"#,
            r#"{"ext":"."}"#,
            r#"{"ext":[".pdf",7]}"#,
            r#"{"ext":"../pdf"}"#,
            r#"{"name_contains":"invented"}"#,
            r#"{"include_subfolders":1}"#,
            r#"{"only_subfolders":"true"}"#,
        ] {
            let raw = format!(r#"["plan",[["move","files","Downloads","Desktop",{bad}]],null]"#);
            assert!(prepared.finish(&raw, text, Local::now()).is_err(), "{bad}");
        }
    }

    #[test]
    fn literal_paths_reject_traversal_in_quoted_and_unquoted_names() {
        let now = Local::now();
        for path in ["../Downloads", "Documents/../Downloads", r"Documents\Downloads", ".."] {
            let text = format!("move PDFs from {path} to Desktop");
            let raw = serde_json::json!(["plan", [["move", "pdfs", path, "Desktop"]], null]).to_string();
            assert!(Prepared::new(&text).unwrap().finish(&raw, &text, now).is_err(), "{path}");
            let text = format!(r#"copy PDFs from Desktop to "{path}""#);
            let raw = r#"["plan",[["copy","pdfs","Desktop","~0~"]],null]"#;
            assert!(Prepared::new(&text).unwrap().finish(raw, &text, now).is_err(), "{path}");
        }
        for name in ["a/b", ".", "..", ""] {
            let text = format!(r#"create "{name}" in Downloads"#);
            let raw = r#"["plan",[["mkdir","~0~","Downloads"]],null]"#;
            assert!(Prepared::new(&text).unwrap().finish(raw, &text, now).is_err(), "{name}");
        }
    }

    #[test]
    #[ignore = "requires VOXI_PLAN_MODEL_DIR pointing to the native v4c package"]
    fn structured_model_native_reports_created_folder_source_examples() {
        let mut model = NativeRewriter::load_plan(std::env::var_os("VOXI_PLAN_MODEL_DIR").unwrap()).unwrap();
        for text in [
            "create a folder in downloads named test1 and move its content to pictures",
            "create a folder in downloads named test1 and delete its content",
        ] {
            let prepared = Prepared::new(text).unwrap();
            let raw = model.rewrite(&prepared.input).unwrap();
            let decoded = prepared.finish(&raw, text, Local::now()).map(|plan| plan.map(|plan| plan.intent));
            eprintln!("{text}\n  raw: {raw}\n  decoded: {decoded:?}");
        }
    }

    #[test]
    #[ignore = "report-only native audit; requires VOXI_PLAN_MODEL_DIR and VOXI_PLAN_AUDIT_OUT"]
    fn structured_model_native_audit() {
        use chrono::TimeZone;
        use std::time::Instant;
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/testing/plan-model-v4-2026-11-17/challenge-003.jsonl");
        let mut model = NativeRewriter::load_plan(std::env::var_os("VOXI_PLAN_MODEL_DIR").unwrap()).unwrap();
        let now = Local.with_ymd_and_hms(2026, 11, 17, 12, 0, 0).single().unwrap();
        let mut records = Vec::new();
        for line in std::fs::read_to_string(path).unwrap().lines().filter(|l| !l.is_empty()) {
            let row: Value = serde_json::from_str(line).unwrap();
            let text = row["text"].as_str().unwrap();
            let prepared = Prepared::new(text).unwrap();
            let start = Instant::now();
            let raw = model.rewrite(&prepared.input);
            let elapsed_ms = start.elapsed().as_secs_f64() * 1000.;
            let actual = raw.as_ref().map_err(ToString::to_string).and_then(|raw| prepared.finish(raw, text, now)).and_then(|plan| {
                // Exercise the fallback validation directly across the frozen
                // corpus, including cases rule-first routing would handle.
                let Some(plan) = plan else { return Ok(None) };
                let (_, when) = scheduler::extract_schedule(text, now)?;
                if !crate::model_schedule_ok(&plan.when, when.as_ref(), text) {
                    return Err("Fallback reading did not match the schedule.".into());
                }
                Ok(Some(plan))
            });
            let target = &row["target"];
            let expected = if target == "REFUSE" {
                None
            } else {
                let mut steps = target["steps"].clone();
                for step in steps.as_array_mut().unwrap() {
                    for arg in step.as_array_mut().unwrap() {
                        if let Some(index) = arg.get("ref").cloned() {
                            *arg = serde_json::json!(["ref", index]);
                        }
                    }
                }
                let wire = serde_json::json!(["plan", steps, target["schedule"]]).to_string();
                Prepared { input: String::new(), bindings: vec![] }.finish(&wire, text, now).unwrap()
            };
            let accepted = matches!(&actual, Ok(Some(_)));
            let correct = match (&actual, &expected) {
                (Ok(Some(a)), Some(b)) => a.intent == b.intent && a.when == b.when,
                (Ok(None) | Err(_), None) => true,
                _ => false,
            };
            records.push(serde_json::json!({"id":row["id"],"text":text,"target":target,"raw":raw.as_ref().ok(),"error":actual.as_ref().err(),"accepted":accepted,"correct":correct,"elapsed_ms":elapsed_ms}));
        }
        assert_eq!(records.len(), 50);
        let output = records.iter().map(|r| format!("{r}\n")).collect::<String>();
        std::fs::write(std::env::var_os("VOXI_PLAN_AUDIT_OUT").unwrap(), output).unwrap();
        eprintln!(
            "Native audit: {} correct plans, {} blocked ({} expected refusals), {} wrongly accepted of 50",
            records.iter().filter(|r| r["accepted"] == true && r["correct"] == true).count(),
            records.iter().filter(|r| r["accepted"] == false).count(),
            records.iter().filter(|r| r["accepted"] == false && r["correct"] == true).count(),
            records.iter().filter(|r| r["accepted"] == true && r["correct"] == false).count()
        );
    }
}
