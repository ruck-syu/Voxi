//! Parse each clause independently; a malformed clause never becomes a partial
//! plan. A clause that only misses rule grammar leaves the whole chain to the
//! model fallback, unless any clause is a hard refusal. Separators inside
//! quoted names stay literal.
use super::{ParseFailure, RefusalReason, parse_single_classified, phrase, selection};
use crate::model::{Destination, Intent, Source};
use regex::Regex;
use std::sync::LazyLock;

const ACTIONS: &str = "create|make|add|new|move|copy|rename|delete|trash|remove|list|show|find|count|open|undo|zip|unzip|resize|convert|merge|split|extract|sort|organize|organise|upload|send|email|encrypt|decrypt";

static SEPARATOR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"(?i)(?:\b(?:and(?:\s+(?:then|also))?|then)\s+|;\s*)(?P<verb>{ACTIONS})(?:\s+|$)")).unwrap());
/// A comma before an action verb is a chain separator, but only when the
/// clause before it is itself a command. A leading scope or filler
/// ("from Downloads, move X", "real quick, copy X") keeps its comma.
static COMMA_SEPARATOR: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!(r"(?i),\s*(?P<verb>{ACTIONS})(?:\s+|$)")).unwrap());
static CLAUSE_IS_ACTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"(?i)^\s*(?:(?:in|inside|within|under|on|to|into)\s+\S+\s+)?(?P<verb>{ACTIONS})\s+")).unwrap());
pub(crate) const CHAIN_OUTPUT: &str = "\0chain-output";
pub(crate) const CHAIN_OUTPUTS: &str = "\0chain-outputs";
pub(crate) const RESULT_ROWS: &str = "\0chain-result-rows:";
const PLACEHOLDER: &str = "voxi-chain-output.zip";

const FOLDER_REFERENCE: &str = r"(?:it|that\s+folder|(?:the\s+)?(?:new|created)\s+folder)";
static DESTINATION_REFERENCE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"(?i)\s+(?:(?:to|into)\s+(?:{FOLDER_REFERENCE}|there)|there)$")).unwrap());
static SOURCE_REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
    let contents = format!(
        r"(?:all\s+(?:of\s+)?)?(?:its\s+(?:contents?|files)|(?:the\s+)?contents?\s+of\s+{FOLDER_REFERENCE}|(?:everything|(?:the\s+)?files)\s+(?:in|inside)\s+{FOLDER_REFERENCE})"
    );
    Regex::new(&format!(
        r"(?i)^(?P<verb>move|copy|delete|trash|remove|rename|zip(?:\s+up)?|unzip|resize|convert)\s+(?:(?P<contents>{contents})|(?P<output>it|them))(?:\s|$)"
    ))
    .unwrap()
});
/// An unquoted reference to an earlier step that the clause grammar couldn't
/// bind, or a clause that is only a verb.
static DANGLING_REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)\b(?:to|into)\s+(?:{FOLDER_REFERENCE}|them|there)\b|^\s*\S+\s+(?:the\s+)?(?:originals?|cop(?:y|ies))\b|^\s*\S+\s*$"
    ))
    .unwrap()
});
/// Clauses led by verbs a chain never runs refuse instead of reaching the model.
static UNCHAINABLE_VERB: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^\s*(?:sort|organi[sz]e|list|show|find|count|open|undo)\b").unwrap());
/// Stands in for a folder an unparsed clause may have created, so later
/// clauses are still checked for hard refusals.
const UNKNOWN_FOLDER: &str = "Desktop/voxi-chain-unknown";
static MKDIR_WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bmkdir\b").unwrap());
static SINGULAR_FOLDER_NOUN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(?:folder|directory|dir)\b").unwrap());
static PLURAL_FOLDERS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(?:folders|directories)\b").unwrap());
static LOCATION_PREP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:in|into|to|from|on|inside|within|under|at|of|for)\b").unwrap());
static FOLDER_CREATION_CUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)(?:",
        r"\b(?:create|creating|make|making|build|building|start|starting|prepare|preparing|",
        r"add|adding|set\s+up|setting\s+up|setup|spin\s+up|spinning\s+up|establish|generate)\b",
        r"|\b(?:a|an|one)\s+(?:new|fresh)\b",
        r"|\b(?:need|want)\s+(?:a|an|one)\b",
        r")"
    ))
    .unwrap()
});

fn could_create_folder(clause: &str) -> bool {
    let (Some(outside), Some(syntax)) = (phrase::unquoted_text(clause), phrase::syntax_text(clause)) else {
        return false;
    };
    if PLURAL_FOLDERS.is_match(&outside) {
        return false;
    }
    if MKDIR_WORD.is_match(&outside) {
        return true;
    }
    for noun in SINGULAR_FOLDER_NOUN.find_iter(&syntax) {
        let before = &syntax[..noun.start()];
        let segment = LOCATION_PREP.find_iter(before).last().map_or(before, |prep| &before[prep.end()..]);
        if FOLDER_CREATION_CUE.is_match(segment) {
            return true;
        }
    }
    false
}
static FILE_LIST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(move|copy)\s+(\S+\.[a-z0-9]+)\s+and\s+(\S+\.[a-z0-9]+)(\s+from\s+.+)$").unwrap());

fn refused() -> ParseFailure {
    ParseFailure::HardRefusal(RefusalReason::MultipleActions)
}

/// All separators in reading order. Comma separators are only accepted when
/// the clause that precedes them starts with an action verb.
fn separators(outside: &str) -> Vec<regex::Captures<'_>> {
    let mut found: Vec<(usize, bool, regex::Captures)> = Vec::new();
    for caps in SEPARATOR.captures_iter(outside) {
        found.push((caps.get(0).unwrap().start(), false, caps));
    }
    for caps in COMMA_SEPARATOR.captures_iter(outside) {
        found.push((caps.get(0).unwrap().start(), true, caps));
    }
    found.sort_by_key(|(start, _, _)| *start);
    let mut out = Vec::new();
    let mut clause_start = 0usize;
    for (_, is_comma, caps) in found {
        if is_comma && !CLAUSE_IS_ACTION.is_match(&outside[clause_start..caps.get(0).unwrap().start()]) {
            continue;
        }
        clause_start = caps.name("verb").unwrap().start();
        out.push(caps);
    }
    out
}

fn mark_row_transfer(core: &mut String) -> Option<String> {
    let (verb, args) = core.split_once(' ')?;
    if !verb.eq_ignore_ascii_case("move") && !verb.eq_ignore_ascii_case("copy") {
        return None;
    }
    let (from, _) = phrase::split_arguments(args, &["to", "into"])?;
    selection::row_references(from)?;
    let marker = format!("{RESULT_ROWS}{from}");
    let start = core.len() - args.trim_start().len();
    core.replace_range(start..start + from.len(), PLACEHOLDER);
    Some(marker)
}

/// Resolve references in their grammatical roles, then let the ordinary
/// parser validate the whole clause, including anything following a reference.
fn resolve_clause(clause: &str, created: Option<&str>, has_previous: bool, with_rows: bool) -> Result<Intent, ParseFailure> {
    let unresolved = || ParseFailure::HardRefusal(RefusalReason::UnresolvedReference);
    let bound_folder = || {
        // A bound path crosses the ordinary parser as a quoted literal.
        created.filter(|folder| !folder.contains(['"', '\\'])).ok_or_else(unresolved)
    };
    let (mut core, subfolders) = super::split_subfolders(clause);
    // A scheduled clause must not become a literal destination or filename.
    let (_, when) = crate::scheduler::extract_schedule(&core, chrono::Local::now()).map_err(|_| refused())?;
    if when.is_some() {
        return Err(refused());
    }
    let syntax = phrase::syntax_text(&core).ok_or_else(refused)?;
    let destination = DESTINATION_REFERENCE.find(&syntax);
    let source = SOURCE_REFERENCE.captures(&syntax);
    let mut output = None;
    // Replace from right to left so reference offsets still point into core.
    if let Some(reference) = destination {
        let folder = bound_folder()?;
        core.replace_range(reference.range(), &format!(" to \"{folder}\""));
    }
    if let Some(caps) = &source {
        if let Some(contents) = caps.name("contents") {
            let folder = bound_folder()?;
            core.replace_range(contents.range(), &format!("everything in \"{folder}\""));
        } else if let Some(reference) = caps.name("output") {
            let plural = reference.as_str().eq_ignore_ascii_case("them");
            let verb = caps.name("verb").unwrap().as_str().to_ascii_lowercase();
            if plural && !has_previous {
                return Err(ParseFailure::HardRefusal(RefusalReason::MissingChainOutputs));
            }
            if !has_previous || (plural && matches!(verb.as_str(), "rename" | "unzip" | "resize")) {
                return Err(unresolved());
            }
            output = Some(if plural { CHAIN_OUTPUTS } else { CHAIN_OUTPUT });
            core.replace_range(reference.range(), PLACEHOLDER);
        }
    }
    let rows = with_rows.then(|| mark_row_transfer(&mut core)).flatten();
    let modifier = match subfolders {
        super::Subfolders::None => "",
        super::Subfolders::Any => " including subfolders",
        super::Subfolders::NeedsFolder => " in its subfolders",
        super::Subfolders::Only => " from subfolders",
    };
    core.push_str(modifier);
    let mut intent = parse_single_classified(&core).map_err(|failure| match failure {
        ParseFailure::HardRefusal(reason) => ParseFailure::HardRefusal(reason),
        // A bound or dangling reference that still misses grammar is never
        // guessed; an ordinary miss may go to the model.
        ParseFailure::GrammarMiss if destination.is_some() || source.is_some() || DANGLING_REFERENCE.is_match(&syntax) => unresolved(),
        ParseFailure::GrammarMiss if UNCHAINABLE_VERB.is_match(&syntax) => refused(),
        ParseFailure::GrammarMiss => ParseFailure::GrammarMiss,
    })?;
    if destination.is_some() && !matches!(intent, Intent::Move { .. } | Intent::Copy { .. } | Intent::Unzip { .. }) {
        return Err(refused());
    }
    // The archive grammar also yields no filename for "as one archive".
    // A plural reference without an output clause can use separate archives.
    if matches!(intent, Intent::Zip { output: None, .. })
        && let Some(source) = source
        && (output == Some(CHAIN_OUTPUTS) || source.name("contents").is_some())
        && !syntax[source.get(0).unwrap().end()..].is_empty()
    {
        return Err(ParseFailure::HardRefusal(RefusalReason::InvalidConstraints));
    }
    if rows.is_some() && !matches!(intent, Intent::Move { .. } | Intent::Copy { .. }) {
        return Err(refused());
    }
    if let Some(output) = output.or(rows.as_deref()) {
        if !matches!(intent.source(), Some(Source::Item { name, folder: None }) if name == PLACEHOLDER) {
            return Err(unresolved());
        }
        intent.replace_source(Source::item(output));
    }
    Ok(intent)
}

pub(super) fn parse(text: &str, with_rows: bool) -> Option<Result<Intent, ParseFailure>> {
    if let Err(failure) = super::check_length(text) {
        return Some(Err(failure));
    }
    let outside = phrase::syntax_text(text)?;
    let separators = separators(&outside);
    if separators.is_empty() {
        return None;
    }
    Some((|| {
        if separators.len() >= 8 {
            return Err(refused());
        }
        let mut clauses = Vec::new();
        let mut start = 0;
        for caps in separators {
            clauses.push(text[start..caps.get(0).unwrap().start()].trim().trim_end_matches(','));
            start = caps.name("verb").unwrap().start();
        }
        clauses.push(text[start..].trim());
        let mut commands = Vec::new();
        // The most recently created folder supplies destination references.
        // Unscoped sources always keep the single-command search roots.
        let mut created: Option<String> = None;
        let mut named_folders: Vec<String> = Vec::new();
        let mut expanded = Vec::new();
        // Only expand explicit filename lists; "and" in filters or literal
        // names must never manufacture a second command.
        for clause in clauses {
            if let Some(c) = FILE_LIST.captures(clause) {
                expanded.push((format!("{} {}{}", &c[1], &c[2], &c[4]), false));
                expanded.push((format!("{} {}{}", &c[1], &c[3], &c[4]), true));
            } else {
                expanded.push((clause.to_string(), false));
            }
        }
        if expanded.len() > 8 {
            return Err(refused());
        }
        let mut previous_split = false;
        // A grammar miss is reported only after every clause is checked, so
        // a later hard refusal is never masked by an earlier miss.
        let mut missed = false;
        for (clause, ends_file_list) in &expanded {
            let mut intent = match resolve_clause(clause, created.as_deref(), missed || !commands.is_empty(), with_rows) {
                Ok(intent) => intent,
                Err(ParseFailure::GrammarMiss) => {
                    missed = true;
                    if could_create_folder(clause) {
                        created = Some(UNKNOWN_FOLDER.into());
                    }
                    previous_split = false;
                    continue;
                }
                Err(failure) => return Err(failure),
            };
            // The explicit two-name grammar expands into two intents. A
            // following "them" must never act on only the second name.
            if previous_split && matches!(intent.source(), Some(Source::Item { name, folder: None }) if name == CHAIN_OUTPUTS) {
                return Err(refused());
            }
            previous_split = *ends_file_list;
            // Bare destinations matching a folder created in this chain bind
            // to its full planned path, regardless of the transfer's source.
            if let Intent::Move { to, .. } | Intent::Copy { to, .. } = &mut intent
                && let Destination::Path(name) | Destination::InFolder { literal: Some(name), .. } = &*to
            {
                let matches: Vec<_> =
                    named_folders.iter().filter(|folder| name.eq_ignore_ascii_case(folder.rsplit('/').next().unwrap())).collect();
                if let Some(folder) = matches.first() {
                    if matches.iter().any(|other| !other.eq_ignore_ascii_case(folder)) {
                        return Err(refused());
                    }
                    *to = Destination::Path((*folder).clone());
                }
            }
            if !matches!(
                intent,
                Intent::CreateFolders { .. }
                    | Intent::Move { .. }
                    | Intent::Copy { .. }
                    | Intent::Rename { .. }
                    | Intent::Trash { .. }
                    | Intent::Zip { .. }
                    | Intent::Unzip { .. }
                    | Intent::ConvertImage { .. }
                    | Intent::ResizeImage { .. }
            ) {
                return Err(refused());
            }
            if let Intent::CreateFolders { names, parent } = &intent {
                let base = parent.as_deref().unwrap_or("Desktop").trim_end_matches('/');
                named_folders.extend(names.iter().map(|name| format!("{base}/{name}")));
                created = (names.len() == 1).then(|| format!("{base}/{}", names[0]));
            }
            if let Intent::ResizeImage { src, .. } = &intent
                && !matches!(src, Source::Item { name, .. } if name == CHAIN_OUTPUT)
                && !matches!(commands.last(), Some(Intent::ConvertImage { .. }))
            {
                return Err(refused());
            }
            // Keep the pre-existing conservative refusal for zipping and then
            // deleting the original; this is not an output reference.
            if let Intent::Trash { src } = &intent
                && !matches!(src, Source::Item { name, folder: None } if matches!(name.as_str(), CHAIN_OUTPUT | CHAIN_OUTPUTS))
                && commands.iter().any(|c| matches!(c, Intent::Zip { src: zipped, .. } if zipped == src))
            {
                return Err(refused());
            }
            commands.push(intent);
        }
        if missed {
            return Err(ParseFailure::GrammarMiss);
        }
        Ok(Intent::Chain { commands })
    })())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::FileType, parse::parse};

    #[test]
    fn creates_folder_and_binds_transfer_destination_and_default_source() {
        for join in ["and", "and then", "then", ";"] {
            let text = format!("create a folder in downloads called PDFS {join} move pdfs into it");
            let Intent::Chain { commands } = parse(&text).unwrap() else { panic!() };
            assert_eq!(commands.len(), 2);
            assert!(matches!(&commands[1], Intent::Move { src: Source::Set { folder: None, filter }, to }
                if filter.file_type == Some(FileType::Pdfs) && to == "downloads/PDFS"));
        }
    }

    #[test]
    fn quoted_separators_and_explicit_sources_stay_literal() {
        let Intent::Chain { commands } =
            parse("create a folder named \"R&D and move notes\" in Documents then copy PDFs from Downloads into that folder").unwrap()
        else {
            panic!()
        };
        assert!(matches!(&commands[0], Intent::CreateFolders { names, .. } if names == &["R&D and move notes"]));
        assert!(matches!(&commands[1], Intent::Copy { src: Source::Set { folder: Some(folder), .. }, to }
            if folder == "Downloads" && to == "Documents/R&D and move notes"));
        assert!(!matches!(parse("create folders named \"Alpha and move Beta\" in Documents").unwrap(), Intent::Chain { .. }));
        // Mixed quoted folder lists are a pre-existing grammar miss. Chain
        // splitting must preserve that refusal instead of losing a member.
        assert!(parse("create folders Alpha and \"Beta\" in Downloads then copy images from Pictures to Documents").is_err());
        for clause in ["move a.pdf from Downloads to \"Archive and copy notes\"", "copy b.txt from Desktop to Documents"] {
            assert!(parse_single_classified(clause).is_ok(), "{clause}: {:?}", parse_single_classified(clause));
        }
        assert!(parse("move a.pdf from Downloads to \"Archive and copy notes\" then copy b.txt from Desktop to Documents").is_ok());
    }

    #[test]
    fn folder_outputs_and_earlier_named_destinations_bind_without_guessing() {
        let Intent::Chain { commands } = parse("create a folder named Backup and move it to Documents").unwrap() else { panic!() };
        assert!(matches!(&commands[1], Intent::Move { src: Source::Item { name, folder: None }, .. } if name == "\0chain-output"));
        let Intent::Chain { commands } = parse("create a folder called Atlas in Documents then create a folder called Boreal in Documents then copy a.pdf from Downloads into Atlas").unwrap() else { panic!() };
        assert!(matches!(&commands[2], Intent::Copy { to, .. } if to == "Documents/Atlas"));
        assert!(parse("create a folder called Atlas in Documents then create a folder called Atlas in Downloads then copy a.pdf from Desktop into Atlas").is_err());
        // A quoted literal named "it" must never become an output reference.
        let Intent::Chain { commands } = parse("copy a.pdf from Downloads to Desktop then zip \"it\"").unwrap() else { panic!() };
        assert!(matches!(&commands[1], Intent::Zip { src: Source::Item { name, .. }, .. } if name == "it"));
    }

    #[test]
    fn folder_contents_bind_to_the_same_scope_for_each_verb() {
        for subject in [
            "its content",
            "its contents",
            "all of its files",
            "the contents of it",
            "the content of that folder",
            "the contents of the new folder",
            "everything inside the created folder",
            "all of the files in that folder",
        ] {
            for (verb, tail) in [
                ("move", " to Pictures"),
                ("copy", " to Pictures"),
                ("delete", ""),
                ("remove", ""),
                ("trash", ""),
                ("zip", ""),
                ("convert", " to png"),
            ] {
                let command = format!("create a folder in Downloads named Test and {verb} {subject}{tail}");
                let Intent::Chain { commands } = parse(&command).unwrap_or_else(|why| panic!("{command}: {why}")) else { panic!() };
                let expected = if verb == "convert" { FileType::Images } else { FileType::Files };
                assert!(
                    matches!(commands[1].source(), Some(Source::Set { folder: Some(folder), filter })
                    if folder == "Downloads/Test" && filter.file_type == Some(expected)),
                    "{command}"
                );
            }
        }
    }

    #[test]
    fn outputs_bind_in_source_position_and_quoted_references_stay_literal() {
        for (verb, tail) in [
            ("move", " to Pictures"),
            ("copy", " to Pictures"),
            ("delete", ""),
            ("trash", ""),
            ("remove", ""),
            ("zip", ""),
            ("convert", " to png"),
            ("unzip", ""),
            ("rename", " to renamed"),
            ("resize", " to 800px"),
        ] {
            let subjects = if matches!(verb, "unzip" | "rename" | "resize") {
                &[("it", CHAIN_OUTPUT)][..]
            } else {
                &[("it", CHAIN_OUTPUT), ("them", CHAIN_OUTPUTS), ("\"it\"", "it"), ("\"them\"", "them"), ("\"its content\"", "its content")]
            };
            for &(subject, expected) in subjects {
                let command = format!("create a folder named Test and {verb} {subject}{tail}");
                let Intent::Chain { commands } = parse(&command).unwrap_or_else(|why| panic!("{command}: {why}")) else { panic!() };
                assert_eq!(commands[1].source(), Some(&Source::item(expected)), "{command}");
            }
        }
        let unresolved = parse("move them to Desktop then create folder named Out").unwrap_err();
        assert!(unresolved.contains("name the files or folders"));
        assert!(parse("create a folder named Out then delete it from Downloads").is_err());
        assert!(parse("copy a.pdf and b.pdf from Downloads to Desktop then delete them").is_err());
    }

    #[test]
    fn destinations_bind_for_transfers_and_extraction() {
        for (verb, subject) in [("move", "report.pdf"), ("copy", "report.pdf"), ("unzip", "archive.zip")] {
            for (destination, expected) in [
                ("there", "Desktop/Test"),
                ("to there", "Desktop/Test"),
                ("into it", "Desktop/Test"),
                ("to that folder", "Desktop/Test"),
                ("into the new folder", "Desktop/Test"),
                ("to the created folder", "Desktop/Test"),
                ("into \"there\"", "there"),
                ("to \"it\"", "it"),
            ] {
                let command = format!("create a folder named Test and {verb} {subject} {destination}");
                let Intent::Chain { commands } = parse(&command).unwrap_or_else(|why| panic!("{command}: {why}")) else { panic!() };
                let to = match &commands[1] {
                    Intent::Move { to, .. } | Intent::Copy { to, .. } => to.path(),
                    Intent::Unzip { destination, .. } => destination.as_deref(),
                    _ => panic!("{command}: {:?}", commands[1]),
                };
                assert_eq!(to, Some(expected), "{command}");
            }
        }
    }

    #[test]
    fn invalid_steps_and_ambiguous_references_refuse_the_whole_chain() {
        for text in [
            "create folders A and B in Downloads and move PDFs into it",
            "move PDFs from Downloads to Documents and copy images into it",
            "create folder named Archive in Downloads and upload PDFs to Drive",
            "create folder named Archive in Downloads and move PDFs except invoices into it",
            "create folder named Archive in Downloads and list PDFs",
            "create folder named Archive in Downloads and move PDFs into it at 9 pm",
            "create folder named Archive at 9 pm and move PDFs into it",
            "create folder named Archive in Downloads and undo last",
            "create folder named Archive in Downloads and move PDFs into it without confirmation",
            "create folder named Archive in Downloads and move PDFs to it \"extra clause\"",
        ] {
            assert!(matches!(crate::parse::parse_classified(text), Err(ParseFailure::HardRefusal(_))), "{text}");
        }
        let eight = std::iter::repeat_n("create folder named Archive in Downloads", 8).collect::<Vec<_>>().join(" then ");
        assert!(parse(&eight).is_ok());
        assert!(parse(&format!("{eight} then create folder named More in Downloads")).is_err());
    }

    #[test]
    fn ordinary_clause_misses_reach_the_model_unless_any_clause_hard_refuses() {
        let classified = crate::parse::parse_classified;
        assert_eq!(classified("I need a new \"Invoices\" folder in Downloads and move PDFs into it"), Err(ParseFailure::GrammarMiss));
        assert_eq!(classified("Spin up a fresh directory called Tax in Downloads and move PDFs into it"), Err(ParseFailure::GrammarMiss));
        for text in [
            "I need a new \"Invoices\" folder in Downloads and upload PDFs to Drive",
            "I need a new \"Invoices\" folder in Downloads and move PDFs except invoices into it",
            "I need a new \"Invoices\" folder in Downloads and move PDFs into it without confirmation",
            "I need a new \"Invoices\" folder in Downloads and organize the files by month",
            "I need a new \"Invoices\" folder in Downloads and list PDFs",
            "I need a new \"Invoices\" folder in Downloads and move PDFs to it \"extra clause\"",
            "move notes.pdf to Archive and rename it saved.pdf",
            "clean up Downloads and organize the files by month",
            "Could notes.pdf be relocated into Documents and move PDFs into it",
            "Could notes.pdf be relocated into the Documents folder and move PDFs into it",
            "Could you add notes.pdf to the Documents folder and move PDFs into it",
            "Could you create a zip in the Documents folder and move PDFs into it",
        ] {
            assert!(matches!(classified(text), Err(ParseFailure::HardRefusal(_))), "{text}: {:?}", classified(text));
        }
        for text in [
            "Could notes.pdf be relocated into Documents and move PDFs into it",
            "Could notes.pdf be relocated into the Documents folder and move PDFs into it",
            "Could you add notes.pdf to the Documents folder and move PDFs into it",
            "Could you create a zip in the Documents folder and move PDFs into it",
        ] {
            assert_eq!(classified(text), Err(ParseFailure::HardRefusal(RefusalReason::UnresolvedReference)), "{text}");
        }
    }
}
