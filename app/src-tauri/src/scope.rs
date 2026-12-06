//! Session-local snapshots of complete, ordered list results.
use crate::{
    model::{Action, EmptyMode, FileType, Filter, Intent, Source},
    parse::{self, selection::MARKER},
};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

pub const FINDER_SELECTION_LABEL: &str = "your Finder selection";

#[derive(Clone)]
struct Entry {
    path: PathBuf,
    identity: Identity,
    removed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Identity {
    file_id: (u64, u64),
    is_dir: bool,
}

fn identity(path: &Path) -> Option<Identity> {
    let m = fs::symlink_metadata(path).ok()?;
    if !(m.is_file() || m.is_dir()) {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(Identity { file_id: (m.dev(), m.ino()), is_dir: m.is_dir() })
    }
    #[cfg(not(unix))]
    {
        let created = m.created().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos() as u64;
        Some(Identity { file_id: (if m.is_dir() { 0 } else { m.len() }, created), is_dir: m.is_dir() })
    }
}

#[derive(Clone)]
pub struct Snapshot {
    entries: Vec<Entry>,
    pub label: String,
    pub folder: Option<PathBuf>,
}
#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    pub count: usize,
    pub label: String,
    pub visible: usize,
}
#[derive(Default)]
pub struct State {
    pub generation: u64,
    pub current: Option<Snapshot>,
}
impl State {
    pub fn clear(&mut self) {
        self.generation += 1;
        self.current = None;
    }
    pub fn publish(&mut self, snapshot: Snapshot) {
        self.generation += 1;
        self.current = Some(snapshot);
    }
    pub fn summary(&self) -> Option<Summary> {
        self.current.as_ref().map(Snapshot::summary)
    }
}
impl Snapshot {
    pub fn capture(paths: Vec<PathBuf>, label: String) -> Option<Self> {
        Self::capture_list(paths, label, None)
    }
    pub fn capture_list(paths: Vec<PathBuf>, label: String, folder: Option<PathBuf>) -> Option<Self> {
        let entries: Option<Vec<_>> = paths
            .into_iter()
            .map(|path| {
                let identity = identity(&path)?;
                (!identity.is_dir || label == FINDER_SELECTION_LABEL).then_some(Entry { identity, path, removed: false })
            })
            .collect();
        Some(Self { entries: entries?, label, folder })
    }

    /// Keep file positions the same as when Finder handed off only files.
    pub(crate) fn files_only(&self) -> Option<(Self, String)> {
        let count = self.entries.iter().filter(|entry| !entry.removed && entry.identity.is_dir).count();
        if count == 0 {
            return None;
        }
        let mut files = self.clone();
        files.entries.retain(|entry| !entry.identity.is_dir);
        let what = if count == 1 { "folder" } else { "folders" };
        Some((files, format!("{count} {what} left out of this command.")))
    }

    pub(crate) fn uses_folders(intent: &Intent) -> bool {
        match intent {
            Intent::Zip { src: Source::Item { .. }, .. } => true,
            Intent::Zip { src: Source::Set { filter, .. }, .. } => filter.file_type.is_none() && filter.ext.is_none(),
            _ => false,
        }
    }

    pub(crate) fn is_selected_folder(&self, path: &Path) -> bool {
        self.entries.iter().any(|entry| !entry.removed && entry.identity.is_dir && entry.path == path)
    }
    pub fn paths(&self) -> Vec<PathBuf> {
        self.entries.iter().filter(|e| !e.removed).map(|e| e.path.clone()).collect()
    }
    pub fn summary(&self) -> Summary {
        Summary {
            count: self.entries.iter().filter(|e| !e.removed).count(),
            visible: self.entries.iter().take(200).filter(|e| !e.removed).count(),
            label: self.label.clone(),
        }
    }
    pub fn validate(&self) -> Result<(), String> {
        if self.entries.iter().any(|e| !e.removed && identity(&e.path) != Some(e.identity)) {
            if self.label == FINDER_SELECTION_LABEL {
                return Err("The items selected in Finder changed. Send your selection to Voxi again.".into());
            }
            return Err("The listed files changed. Run the list command again before using these results.".into());
        }
        Ok(())
    }
    pub fn apply(&mut self, actions: &[Action]) {
        for action in actions {
            for entry in &mut self.entries {
                if entry.removed {
                    continue;
                }
                let next = match action {
                    Action::Move { from, to } if *from == entry.path => Some(to.clone()),
                    Action::Rename { path, new_name } if *path == entry.path => path.parent().map(|p| p.join(new_name)),
                    _ => None,
                };
                if let Some(next) = next {
                    entry.path = next;
                }
                // Only refresh identities for files this confirmed action changed.
                let touched = match action {
                    Action::Move { to, .. } => *to == entry.path,
                    Action::Rename { path, new_name } => path.parent().is_some_and(|p| p.join(new_name) == entry.path),
                    Action::ResizeImage { path, .. } | Action::Restore { to: path, .. } => *path == entry.path,
                    _ => false,
                };
                if touched && let Some(id) = identity(&entry.path) {
                    entry.identity = id;
                }
            }
            // Keep the original row slots so later numbers never shift to another file.
            if let Action::Trash { path } = action {
                for entry in &mut self.entries {
                    if entry.path == *path {
                        entry.removed = true;
                    }
                }
            }
        }
    }
}

pub(crate) fn subfolder_boundary(folder: Option<&Path>) -> Result<&Path, String> {
    folder.ok_or_else(|| "Name the folder whose subfolders to use, such as “delete PDFs in Downloads from subfolders”.".into())
}

pub(crate) fn is_nested_in(path: &Path, folder: &Path) -> bool {
    crate::fsx::canonical(path).parent().is_some_and(|parent| parent != folder && parent.starts_with(folder))
}

/// Only source arguments are substituted. Quoted names and destinations remain literal.
pub fn parse_followup(text: &str, snapshot: &Snapshot) -> Result<Option<Intent>, String> {
    parse::check_length(text).map_err(|_| "That command is too long.".to_string())?;
    let normalized = parse::phrase::normalize(text);
    if !parse::allows_scoped_reference(&normalized) {
        return Ok(None);
    }
    let (cleaned, subfolders) = parse::split_subfolders(&normalized);
    let cleaned = if snapshot.label == FINDER_SELECTION_LABEL { finder_shorthand(&cleaned).unwrap_or(cleaned) } else { cleaned };
    let Some(unquoted) = parse::phrase::unquoted_text(&cleaned) else { return Ok(None) };
    for reference in parse::selection::REFERENCES.captures_iter(&unquoted) {
        let matched = reference.get(0).unwrap();
        let replacement = format!("{}\"{MARKER}\"{}", &cleaned[..matched.start()], &cleaned[matched.end()..]);
        let Ok(mut intent) = parse::parse(&replacement) else { continue };
        let target_reference = matches!(&intent, Intent::Reveal { target } | Intent::Size { folder: target } if target == MARKER);
        if !target_reference && !matches!(intent.source(), Some(Source::Item { name, folder: None }) if name == MARKER) {
            continue;
        }
        let only_subfolders = subfolders == parse::Subfolders::Only;
        let boundary = matches!(subfolders, parse::Subfolders::Only | parse::Subfolders::NeedsFolder)
            .then(|| subfolder_boundary(snapshot.folder.as_deref()))
            .transpose()?;
        let type_noun = parse::selection::type_noun(&reference);
        let zip = snapshot.label == FINDER_SELECTION_LABEL && matches!(intent, Intent::Zip { .. });
        let folder = type_noun.is_some_and(|noun| noun.eq_ignore_ascii_case("folder") || noun.eq_ignore_ascii_case("folders"));
        if folder && snapshot.label != FINDER_SELECTION_LABEL {
            continue;
        }
        let include_folders = zip
            && (folder
                || type_noun.is_none()
                    && !matched
                        .as_str()
                        .split_whitespace()
                        .any(|word| word.eq_ignore_ascii_case("file") || word.eq_ignore_ascii_case("files")));
        if folder && !zip {
            return Err("This command uses files from your Finder selection. You can zip or empty selected folders.".into());
        }
        let plural_folders = type_noun.is_some_and(|noun| noun.eq_ignore_ascii_case("folders"));
        if plural_folders && snapshot.entries.iter().any(|entry| !entry.removed && !entry.identity.is_dir) {
            return Err("Your Finder selection includes files. Select only folders, or say “zip these”.".into());
        }
        let files = (!include_folders).then(|| snapshot.files_only()).flatten();
        let snapshot = if let Some((files, notice)) = &files {
            if files.summary().count == 0 {
                return Err(notice.clone());
            }
            files
        } else {
            snapshot
        };
        let (file_type, ext) = reference_type(type_noun);
        let plain = matched.as_str().split_whitespace().last().unwrap_or("").to_ascii_lowercase();
        let edge = reference.name("edge");
        let count = reference.name("count").map(|count| count.as_str());
        let positional = parse::selection::position(&reference);
        let single = type_noun.is_some_and(|noun| noun.eq_ignore_ascii_case("folder"))
            || reference.name("single").is_some()
            || matches!(plain.as_str(), "it" | "file") && file_type == FileType::Files
            || matches!(intent, Intent::Rename { .. } | Intent::Reveal { .. });
        if let Some(count) = reference.name("assert_count")
            && count.as_str().parse::<usize>() != Ok(snapshot.summary().count)
        {
            return Err("The Finder selection has a different number of items. Update it or name the items you want to use.".into());
        }
        let result_rows = edge
            .zip(count)
            .filter(|(_, count)| *count != "1")
            .map(|(edge, count)| snapshot.result_rows(edge.as_str().eq_ignore_ascii_case("last"), count))
            .transpose()?;
        if single && result_rows.is_some() {
            return Err("Name one file or give its position in the displayed list.".into());
        }
        let filter = Filter {
            result_rows,
            file_type: (!include_folders).then_some(file_type),
            ext,
            include_subfolders: subfolders != parse::Subfolders::None,
            only_subfolders,
            ..Default::default()
        };
        let source = if let Some(word) = positional {
            let entry = snapshot.position(word, type_noun.map(|_| &filter), folder)?;
            if only_subfolders && boundary.is_some_and(|folder| !is_nested_in(&entry.path, folder)) {
                return Err("That file isn't in a subfolder of the listed folder.".into());
            }
            Source::item(&entry.path.to_string_lossy())
        } else if single {
            let mut entries = snapshot.entries.iter().filter(|entry| {
                !entry.removed && (!folder || entry.identity.is_dir) && crate::plan::matches_file_type(&entry.path, &filter)
            });
            let help = if folder {
                "Select one folder in Finder or name the folder to zip."
            } else if include_folders {
                "Select one item in Finder or say “zip these” to zip the whole selection."
            } else {
                "Name a file or its position in the displayed list, such as “the first file”."
            };
            let entry = entries.next().filter(|_| entries.next().is_none()).ok_or(help)?;
            if only_subfolders && boundary.is_some_and(|folder| !is_nested_in(&entry.path, folder)) {
                return Err("That file isn't in a subfolder of the listed folder.".into());
            }
            Source::item(&entry.path.to_string_lossy())
        } else {
            Source::Set { folder: None, filter }
        };
        match (&mut intent, source) {
            (Intent::Reveal { target }, Source::Item { name, .. }) => *target = name,
            (Intent::Size { .. }, src) => intent = Intent::SizeSelection { src },
            (_, src) => intent.replace_source(src),
        }
        return Ok(Some(intent));
    }
    Ok(None)
}

fn reference_type(noun: Option<&str>) -> (FileType, Option<Vec<String>>) {
    if noun.is_some_and(|noun| noun.eq_ignore_ascii_case("zip") || noun.eq_ignore_ascii_case("zips")) {
        return (FileType::Archives, Some(vec!["zip".into()]));
    }
    noun.and_then(parse::phrase::type_word).unwrap_or((FileType::Files, None))
}

/// Most folders "empty these folders" can name at once: one chain step each.
const MAX_EMPTIED_FOLDERS: usize = 8;

/// Clearing out folders selected in Finder ("empty these folders", "delete PDFs
/// in this folder") becomes one step per folder that names it by its full path.
/// The command then no longer depends on the selection, so it can repeat, and
/// the usual named-folder rules (allowed roots, never a top-level folder) apply.
/// `command` is the text without its schedule. Returns `None` when the
/// selection has no folders or the command doesn't clear out the selection.
pub(crate) fn empty_selected_folders(command: &str, snapshot: &Snapshot) -> Result<Option<String>, String> {
    if snapshot.label != FINDER_SELECTION_LABEL || command.contains(MARKER) {
        return Ok(None);
    }
    let folders: Vec<&Path> = snapshot.entries.iter().filter(|e| !e.removed && e.identity.is_dir).map(|e| e.path.as_path()).collect();
    let normalized = parse::phrase::normalize(command);
    let stripped = parse::strip_fillers(&normalized, false);
    let (core, mode) = parse::split_empty_mode(&stripped);
    let core = if mode.is_some() { core } else { &normalized };
    if folders.is_empty() || !parse::allows_scoped_reference(core) {
        return Ok(None);
    }
    let (cleaned, subfolders) = parse::split_subfolders(core);
    let Some(unquoted) = parse::phrase::unquoted_text(&cleaned) else { return Ok(None) };
    for reference in parse::selection::REFERENCES.captures_iter(&unquoted) {
        let matched = reference.get(0).unwrap();
        let words = matched.as_str().to_ascii_lowercase();
        let noun = parse::selection::type_noun(&reference).map(str::to_ascii_lowercase);
        // Only the whole selection or "this folder": positions, counts, files,
        // bare numbers and "everything" keep their usual meaning.
        let positional =
            ["ordinal", "edge", "number", "index", "hash", "assert_count"].into_iter().any(|key| reference.name(key).is_some());
        if positional
            || noun.as_deref().is_some_and(|noun| !noun.starts_with("folder"))
            || matches!(words.as_str(), "everything" | "all" | "lot" | "results")
            || words.split_whitespace().any(|word| word == "file" || word == "files")
        {
            continue;
        }
        // The canonical wording ("delete everything in …") so the steps chain.
        let (prefix, tail) = (&cleaned[..matched.start()], &cleaned[matched.end()..]);
        let marker = format!("\"{MARKER}\"");
        let marked = parse::strip_fillers(&format!("{prefix}{marker}{tail}"), false);
        let marked = if marked.eq_ignore_ascii_case(&format!("clear out {marker}")) { format!("clear {marker}") } else { marked };
        let marked = parse::canonical_in_scope(&marked);
        let Some((before, after)) = marked.split_once(&marker) else { continue };
        let Ok(Intent::Trash { src: Source::Set { folder: Some(folder), mut filter } }) = parse::parse(&marked) else { continue };
        if folder != MARKER {
            continue;
        }
        if subfolders != parse::Subfolders::None || filter.include_subfolders {
            return Err("Say “empty these folders” to trash all their contents, or add “keep subfolders” for files only.".into());
        }
        let suffix = if parse::empties_folder(before) && after.is_empty() {
            let mode = mode.unwrap_or(EmptyMode::All);
            filter.empty_mode = Some(mode);
            match mode {
                EmptyMode::All => " including subfolders themselves",
                EmptyMode::FilesOnly => " but keep subfolders",
            }
        } else if mode.is_some() {
            return Err("Use “keep subfolders” with an empty-folder command.".into());
        } else {
            ""
        };
        if (reference.name("single").is_some() || noun.as_deref() == Some("folder")) && folders.len() != 1 {
            return Err("Select one folder in Finder, or say “empty these folders”.".into());
        }
        if folders.len() > MAX_EMPTIED_FOLDERS {
            return Err(format!("Voxi can empty up to {MAX_EMPTIED_FOLDERS} folders at once. Select fewer folders."));
        }
        if filter.empty_mode == Some(EmptyMode::All)
            && folders.iter().enumerate().any(|(i, folder)| folders[i + 1..].iter().any(|other| crate::plan::overlaps(folder, other)))
        {
            return Err("Select folders that don't contain one another before emptying them together.".into());
        }
        let unnamed = |folder: &Path| {
            format!("Voxi can't empty “{}” from a Finder selection. Name the folder in the command instead.", folder.display())
        };
        let mut steps = Vec::new();
        let mut expected = Vec::new();
        for folder in &folders {
            // Folder lookup trims names, so "Scans " would land on "Scans".
            let path = folder
                .to_str()
                .filter(|path| !path.contains('"') && path.trim() == *path && !path.ends_with('/'))
                .ok_or_else(|| unnamed(folder))?;
            steps.push(format!("{before}\"{path}\"{after}{suffix}"));
            expected.push(Intent::Trash { src: Source::Set { folder: Some(path.into()), filter: filter.clone() } });
        }
        let steps = steps.join(" then ");
        // The text must read back as exactly these folders. Reading a name as
        // words (curly quotes, commas, doubled spaces) could point elsewhere.
        let expected = if expected.len() == 1 { expected.remove(0) } else { Intent::Chain { commands: expected } };
        if parse::parse(&steps).ok() != Some(expected) {
            return Err(if folders.len() == 1 {
                unnamed(folders[0])
            } else {
                "Voxi couldn't empty these folders together. Say “empty these folders”, or name each folder.".into()
            });
        }
        return Ok(Some(steps));
    }
    Ok(None)
}

fn finder_shorthand(text: &str) -> Option<String> {
    let canonical = parse::canonical_in_scope(text);
    let lower = canonical.to_ascii_lowercase();
    let words = lower.strip_prefix("to ").unwrap_or(&lower);
    let command = match words {
        "pdf" => "make a PDF from these",
        "zip" | "compress" => "zip these",
        "duplicate" => "duplicate these",
        "unzip" | "extract" | "unpack" => "unzip these",
        "info" | "file info" | "get info" => "info on these",
        "size" => "size of these",
        "png" | "jpg" | "jpeg" | "webp" | "heic" => return Some(format!("convert these to {words}")),
        _ => return (canonical != text).then_some(canonical),
    };
    Some(command.into())
}

impl Snapshot {
    pub(crate) fn chain_rows(&self, source: &str) -> Result<Vec<PathBuf>, String> {
        let rows = parse::selection::row_references(source).ok_or("Name the positions of the files in the displayed results.")?;
        let mut paths = Vec::new();
        let mut seen = HashSet::new();
        for (position, noun) in rows {
            let (file_type, ext) = reference_type(noun);
            let filter = Filter { file_type: Some(file_type), ext, ..Default::default() };
            let entry = self.position(position, noun.map(|_| &filter), false)?;
            if seen.insert(&entry.path) {
                paths.push(entry.path.clone());
            }
        }
        Ok(paths)
    }

    fn result_rows(&self, last: bool, count: &str) -> Result<std::ops::Range<usize>, String> {
        let visible = self.entries.iter().take(200).filter(|entry| !entry.removed).count();
        let count = count
            .parse::<usize>()
            .ok()
            .filter(|count| *count > 0 && *count <= visible)
            .ok_or("That range isn't in the displayed results. Choose fewer files or run another list command.")?;
        Ok(if last { visible - count..visible } else { 0..count })
    }

    fn position(&self, word: &str, filter: Option<&Filter>, folders_only: bool) -> Result<&Entry, String> {
        const ORDINALS: &[&str] = &[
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
            "eleventh",
            "twelfth",
            "thirteenth",
            "fourteenth",
            "fifteenth",
        ];
        let word = word.to_ascii_lowercase();
        let mut entries = self
            .entries
            .iter()
            .take(200)
            .filter(|entry| !folders_only || entry.identity.is_dir)
            .filter(|entry| filter.is_none_or(|filter| !entry.removed && crate::plan::matches_file_type(&entry.path, filter)));
        let index = || {
            ORDINALS
                .iter()
                .position(|ordinal| *ordinal == word)
                .or_else(|| word.trim_end_matches(|c: char| c.is_ascii_alphabetic()).parse::<usize>().ok()?.checked_sub(1))
        };
        let entry = if word == "last" {
            entries.rev().find(|entry| !entry.removed)
        } else {
            index().and_then(|index| entries.nth(index)).filter(|entry| !entry.removed)
        };
        entry.ok_or_else(|| "That position isn't in the displayed results. Name a listed file or run another list command.".into())
    }
}

/// Why `prepare` produced no intent.
#[derive(Debug, PartialEq, Eq)]
pub enum PrepareError {
    /// The parser didn't recognize the command; holds the trimmed text.
    NotUnderstood(String),
    /// A specific problem to show the user.
    Problem(String),
}

impl std::fmt::Display for PrepareError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotUnderstood(text) => write!(f, "Voxi doesn't understand “{text}”."),
            Self::Problem(message) => f.write_str(message),
        }
    }
}

#[cfg(test)]
pub fn prepare(text: &str, snapshot: Option<&Snapshot>) -> Result<(Intent, bool), PrepareError> {
    crate::parse::check_length(text).map_err(|_| PrepareError::Problem("That command is too long.".to_string()))?;
    prepare_parsed(text, snapshot, parse::parse_classified(text).as_ref().map_err(|failure| *failure))
}

pub(crate) fn prepare_parsed(
    text: &str,
    snapshot: Option<&Snapshot>,
    parsed: Result<&Intent, parse::ParseFailure>,
) -> Result<(Intent, bool), PrepareError> {
    if snapshot.is_some_and(|snapshot| snapshot.label != FINDER_SELECTION_LABEL)
        && let Some(intent) = parse::parse_result_chain(text)
    {
        return Ok((intent, true));
    }
    if let Ok(intent @ Intent::Chain { .. }) = parsed {
        if snapshot.is_some() {
            return Err(PrepareError::Problem("Clear the previous result list before chaining commands.".into()));
        }
        return Ok((intent.clone(), false));
    }
    if let Ok(intent @ (Intent::SortSelectionByType | Intent::SortSelectionByMonth)) = parsed {
        return Ok((intent.clone(), snapshot.is_some()));
    }
    if let Some(snapshot) = snapshot
        && let Some(intent) = parse_followup(text, snapshot).map_err(PrepareError::Problem)?
    {
        return Ok((intent, true));
    }
    // Same split as `parse::parse`, kept as a type instead of an echoed string.
    let intent = parsed.map_err(|failure| match failure.message() {
        Some(message) => PrepareError::Problem(message.into()),
        None => PrepareError::NotUnderstood(text.trim().to_string()),
    })?;
    let scoped = snapshot.is_some_and(|snapshot| match intent.source() {
        Some(Source::Set { folder: None, .. }) => true,
        Some(Source::Item { name, folder: None }) if !name.contains('/') && !name.starts_with('~') => {
            crate::plan::scope_matches(name, snapshot.paths())
        }
        _ => false,
    });
    Ok((intent.clone(), scoped))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_separates_unknown_commands_from_problems() {
        assert_eq!(prepare("  wibble the frobnicator  ", None).unwrap_err(), PrepareError::NotUnderstood("wibble the frobnicator".into()));
        let long = "a".repeat(20_000);
        assert_eq!(prepare(&long, None).unwrap_err(), PrepareError::Problem("That command is too long.".into()));
        assert!(prepare("list files in Downloads", None).is_ok());
    }
}
