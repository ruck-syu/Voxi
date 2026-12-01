use super::*;
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    path::{Component, Path},
    process::Command,
};

// A generated 4×4 RGB PNG. It is large enough to test in-place resizing.
const PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 4, 0, 0, 0, 4, 8, 2, 0, 0, 0, 38, 147, 9, 41, 0, 0, 0, 16, 73,
    68, 65, 84, 120, 156, 99, 152, 96, 236, 2, 71, 12, 196, 113, 0, 176, 99, 16, 113, 121, 93, 193, 70, 0, 0, 0, 0, 73, 69, 78, 68, 174,
    66, 96, 130,
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    name: String,
    #[serde(default)]
    cause: String,
    files: Vec<String>,
    #[serde(default)]
    directories: Vec<String>,
    #[serde(default)]
    archives: BTreeMap<PathBuf, PathBuf>,
    selected: Vec<String>,
    command: Commands,
    selection_notice: Option<String>,
    command_notice: Option<String>,
    #[serde(default)]
    local_model: bool,
    known_failure: Option<KnownFailure>,
    expect: Expected,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Commands {
    One(String),
    Many(Vec<String>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KnownFailure {
    reason: String,
    error_contains: String,
}

#[derive(Debug, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Expected {
    Changes {
        plan: Vec<(String, String, String)>,
        #[serde(default)]
        remove: Vec<PathBuf>,
        #[serde(default)]
        add: BTreeMap<PathBuf, Addition>,
        #[serde(default)]
        undo_directories: Vec<PathBuf>,
    },
    Problem {
        problem: String,
    },
    NotUnderstood {
        not_understood: String,
    },
    Refusal {
        refusal: bool,
    },
    Info {
        info: String,
        rows: Vec<String>,
        total: usize,
    },
    Finder {
        finder: PathBuf,
    },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Addition {
    From(PathBuf),
    Directory,
    PdfPages(usize),
    ZipEntries(Vec<String>),
    Jpeg,
    PngWidth(u32),
}

// None denotes a directory. Files are compared byte for byte.
type Layout = BTreeMap<PathBuf, Option<Vec<u8>>>;

fn collect(home: &Path, relative: &Path, entries: &mut Layout) -> std::io::Result<()> {
    let path = home.join(relative);
    let kind = fs::symlink_metadata(&path)?.file_type();
    if kind.is_dir() {
        entries.insert(relative.into(), None);
        for entry in fs::read_dir(path)? {
            collect(home, &relative.join(entry?.file_name()), entries)?;
        }
    } else if kind.is_file() {
        entries.insert(relative.into(), Some(fs::read(path)?));
    } else {
        return Err(std::io::Error::other(format!("unexpected file type at {}", relative.display())));
    }
    Ok(())
}

fn layout(home: &Path, include_trash: bool) -> Result<Layout, String> {
    let mut entries = Layout::new();
    for folder in FIXTURE_FOLDERS.into_iter().chain(include_trash.then_some(".Trash")) {
        collect(home, Path::new(folder), &mut entries).map_err(|e| format!("inspect {folder}: {e}"))?;
    }
    // Keep the backup layout and contents visible while normalizing its clock-based directory.
    Ok(entries.into_iter().map(|(path, entry)| (normalized_backup(path), entry)).collect())
}

fn normalized_backup(path: PathBuf) -> PathBuf {
    let parts: Vec<_> = path.iter().collect();
    if parts.len() >= 4
        && parts[1] == "_to_delete"
        && parts[2] == ".voxi-originals"
        && parts[3].to_str().is_some_and(|part| chrono::NaiveDateTime::parse_from_str(part, "%Y%m%d-%H%M%S").is_ok())
    {
        return parts[..3]
            .iter()
            .copied()
            .chain(std::iter::once(std::ffi::OsStr::new("{stamp}")))
            .chain(parts[4..].iter().copied())
            .collect();
    }
    path
}

fn check_layout(stage: &str, expected: &Layout, actual: &Layout) -> Result<(), String> {
    let missing: Vec<_> = expected.keys().filter(|path| !actual.contains_key(*path)).collect();
    let extra: Vec<_> = actual.keys().filter(|path| !expected.contains_key(*path)).collect();
    let changed: Vec<_> =
        expected.iter().filter(|(path, bytes)| actual.get(*path).is_some_and(|entry| entry != *bytes)).map(|(p, _)| p).collect();
    if missing.is_empty() && extra.is_empty() && changed.is_empty() {
        Ok(())
    } else {
        Err(format!("{stage}: missing {missing:?}, extra {extra:?}, changed {changed:?}"))
    }
}

fn check_path(path: &Path, allow_trash: bool) {
    assert!(path.components().all(|part| matches!(part, Component::Normal(_))), "unsafe fixture path: {path:?}");
    assert!(
        path.components().count() > 1
            && path
                .iter()
                .next()
                .and_then(|part| part.to_str())
                .is_some_and(|root| FIXTURE_FOLDERS.contains(&root) || (allow_trash && root == ".Trash")),
        "fixture paths must stay inside a test folder: {path:?}"
    );
}

fn expected_entry(kind: &Addition, path: &Path, home: &Path, before: &Layout, actual: &Layout) -> Result<Option<Vec<u8>>, String> {
    let bytes = match kind {
        Addition::From(source) => return Ok(before.get(source).unwrap_or_else(|| panic!("missing fixture source {source:?}")).clone()),
        Addition::Directory => return Ok(None),
        _ => actual.get(path).and_then(Option::as_ref).ok_or_else(|| format!("missing generated file {path:?}"))?,
    };
    match kind {
        Addition::PdfPages(expected) => {
            let pages = pdf::page_count(&home.join(path))?;
            if pages != *expected {
                return Err(format!("{path:?}: expected {expected} PDF pages, got {pages}"));
            }
        }
        Addition::ZipEntries(expected) => {
            // The system unzip listing mangles some Unicode entry names in ditto ZIPs.
            let output = Command::new("/usr/bin/tar")
                .arg("-tf")
                .arg(home.join(path))
                .env("LC_ALL", "en_US.UTF-8")
                .output()
                .map_err(|e| e.to_string())?;
            let listing = String::from_utf8_lossy(&output.stdout);
            let mut members: Vec<_> = listing.lines().filter(|name| !name.starts_with("__MACOSX/")).collect();
            members.sort_unstable();
            let mut expected = expected.clone();
            expected.sort_unstable();
            if !output.status.success() || members != expected {
                return Err(format!(
                    "{path:?}: expected ZIP members {expected:?}, got {members:?} ({})",
                    String::from_utf8_lossy(&output.stderr)
                ));
            }
        }
        Addition::Jpeg if !bytes.starts_with(&[0xff, 0xd8, 0xff]) || !bytes.ends_with(&[0xff, 0xd9]) => {
            return Err(format!("{path:?} is not a JPEG"));
        }
        Addition::PngWidth(width)
            if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") || bytes.get(16..20) != Some(width.to_be_bytes().as_slice()) =>
        {
            return Err(format!("{path:?} is not a {width}px-wide PNG"));
        }
        _ => {}
    }
    Ok(Some(bytes.clone()))
}

fn run_case(case: &Case, command: &str, model_dir: Option<&Path>) -> Result<(), String> {
    let fixture = Fixture::new();
    let home = &fixture.home;
    // Production uses the system Trash. The existing test backend uses this folder.
    fs::create_dir(home.join(".Trash")).unwrap();
    for dir in &case.directories {
        check_path(Path::new(dir), false);
        fs::create_dir_all(home.join(dir)).unwrap();
    }
    for file in &case.files {
        check_path(Path::new(file), false);
        let path = home.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, if file.ends_with(".png") { PNG } else { file.as_bytes() }).unwrap();
    }
    for (archive, member) in &case.archives {
        check_path(archive, false);
        check_path(member, false);
        let archive = home.join(archive);
        fs::create_dir_all(archive.parent().unwrap()).unwrap();
        let member = home.join(member);
        let status = Command::new("/usr/bin/zip")
            .current_dir(member.parent().unwrap())
            .args(["-q", "-X"])
            .arg(archive)
            .arg(member.file_name().unwrap())
            .status()
            .unwrap();
        assert!(status.success());
    }
    let original = layout(home, false)?;
    let before = layout(home, true)?;
    let urls = case.selected.iter().map(|path| {
        check_path(Path::new(path), false);
        assert!(original.contains_key(Path::new(path)), "unknown selection path {path:?}");
        tauri::Url::from_file_path(home.join(path)).unwrap()
    });
    let (_, notice) = take_selection(&fixture.state, finder_selection::paths_from_urls(urls.collect()));
    let notice_matches = match &case.selection_notice {
        Some(expected) => notice.as_ref().is_some_and(|actual| actual.contains(expected)),
        None => notice.is_none(),
    };
    if !notice_matches {
        return Err(format!("Finder notice: expected {:?}, got {notice:?}", case.selection_notice));
    }
    if let Expected::Finder { finder } = &case.expect {
        // The real executor calls /usr/bin/open. Check the concrete Finder action
        // without opening a window for every wording in the corpus.
        let scope = fixture.state.result_scope.lock().unwrap().current.clone();
        let (intent, scoped) = scope::prepare(command, scope.as_ref()).map_err(|error| error.to_string())?;
        let roots = fixture.state.roots.read().unwrap();
        let history = fixture.state.history.lock().unwrap();
        let planned = Planner::new(&roots, &HashMap::new()).with_scope(scope.filter(|_| scoped)).plan(&intent, &history);
        let expected = Action::OpenInFinder { path: home.join(finder), reveal: true };
        match planned {
            Ok(Planned::Direct { action, .. }) if action == expected => {}
            other => {
                return Err(format!(
                    "expected Finder action for {finder:?}, got {}",
                    match other {
                        Ok(Planned::Direct { action, .. }) => format!("{action:?}"),
                        Ok(_) => "a different plan".into(),
                        Err(error) => format!("{error:?}"),
                    }
                ));
            }
        }
        return check_layout("after Finder planning", &before, &layout(home, true)?);
    }
    let month = case
        .selected
        .first()
        .and_then(|path| fs::metadata(home.join(path)).ok())
        .and_then(|metadata| metadata.created().ok())
        .map(|date| chrono::DateTime::<chrono::Local>::from(date).format("%Y-%m").to_string());
    let expand_month = |value: &str| value.replace("{month}", month.as_deref().unwrap_or("{month}"));
    let plan_command = |text: &str, request, undo_of, model_dir: Option<&Path>| {
        plan_input_routed(
            &fixture.state,
            text.into(),
            HashMap::new(),
            request,
            undo_of,
            &search::Control::default(),
            ModelRouting {
                enabled: model_dir.is_some(),
                mode: plan_model::RoutingMode::Fallback,
                interpret: &|text, control, now| {
                    plan_model::interpret_at(text, model_dir.expect("model routing is disabled"), || control.is_cancelled(), now)
                },
            },
        )
    };
    let outcome = plan_command(command, 1, None, model_dir);
    check_layout("after preview", &before, &layout(home, true)?)?;
    if let Some(notice) = &case.command_notice {
        let found = match &outcome {
            Outcome::Plan { warnings, .. } => warnings.iter().any(|warning| warning.contains(notice)),
            Outcome::Info { summary, .. } => summary.contains(notice),
            _ => false,
        };
        if !found {
            return Err(format!("expected command notice {notice:?}, got {outcome:?}"));
        }
    }
    let (plan, remove, add, undo_directories) = match (&case.expect, &outcome) {
        (Expected::Changes { plan, remove, add, undo_directories }, _) => (plan, remove, add, undo_directories),
        (Expected::Problem { problem }, Outcome::Problem { message }) if message.contains(problem) => {
            return check_refusal(&fixture.state);
        }
        (Expected::NotUnderstood { not_understood }, Outcome::NotUnderstood { text })
            if text == &not_understood.replace("{command}", command) =>
        {
            return check_refusal(&fixture.state);
        }
        (Expected::Refusal { refusal: true }, Outcome::NotUnderstood { .. } | Outcome::Problem { .. }) => {
            return check_refusal(&fixture.state);
        }
        (Expected::Info { info, rows: expected, total: count }, Outcome::Info { title, rows, total, .. })
            if title.contains(info) && total == count && rows.iter().map(|row| &row.name).eq(expected) =>
        {
            return check_refusal(&fixture.state);
        }
        (expected, _) => return Err(format!("expected {expected:?}, got {outcome:?}")),
    };
    let Outcome::Plan { id, total, items, scope_notice, model_interpreted, is_undo: false, scheduled_for: None, .. } = outcome else {
        return Err(format!("expected an immediate preview, got {outcome:?}"));
    };
    if scope_notice.as_deref() != Some("Using your Finder selection.") || model_interpreted != case.local_model {
        return Err(format!("unexpected preview routing: scope {scope_notice:?}, model interpreted {model_interpreted}"));
    }
    if total != plan.len()
        || items.len() != total
        || items.iter().zip(plan).any(|(item, (kind, primary, detail))| {
            item.kind != *kind || item.primary != expand_month(primary) || !item.detail.contains(&expand_month(detail))
        })
    {
        return Err(format!("preview: expected {plan:?}, got {items:?}"));
    }
    let result = confirm_input(&fixture.state, id)?;
    if !matches!(result.status, model::RunStatus::Completed) || !result.undoable || result.done != total {
        return Err(format!("execute: {result:?}"));
    }
    let after = layout(home, true)?;
    let result_check = (|| {
        let mut expected = before.clone();
        for path in remove {
            check_path(path, false);
            assert!(expected.remove(path).is_some(), "missing fixture removal {path:?}");
        }
        for (path, kind) in add {
            let path = PathBuf::from(expand_month(&path.to_string_lossy()));
            check_path(&path, true);
            expected.insert(path.clone(), expected_entry(kind, &path, home, &before, &after)?);
        }
        check_layout("after execute", &expected, &after)
    })();

    let undo = plan_command("undo last", 2, result.entry_id, None);
    let Outcome::Plan { id, is_undo: true, .. } = undo else { return Err(format!("expected an undo preview, got {undo:?}")) };
    check_layout("after undo preview", &after, &layout(home, true)?)?;
    let result = confirm_input(&fixture.state, id)?;
    if !matches!(result.status, model::RunStatus::Completed) {
        return Err(format!("undo: {result:?}"));
    }
    let mut original = original;
    for dir in undo_directories {
        check_path(dir, false);
        original.insert(dir.clone(), None);
    }
    check_layout("after undo", &original, &layout(home, false)?)?;
    for (path, kind) in add {
        if matches!(kind, Addition::ZipEntries(_)) {
            let trashed = home.join(".Trash").join(path.file_name().unwrap());
            let bytes = fs::read(&trashed).map_err(|e| format!("read trashed archive {trashed:?}: {e}"))?;
            if after.get(path).and_then(Option::as_ref) != Some(&bytes) {
                return Err(format!("undo did not Trash the archive {path:?} intact"));
            }
        }
    }
    result_check
}

fn check_refusal(state: &AppState) -> Result<(), String> {
    if state.pending.lock().unwrap().is_none() { Ok(()) } else { Err("refusal left a pending preview".into()) }
}

#[test]
fn finder_folder_zip_refuses_nested_symlink_at_confirmation() {
    let fixture = Fixture::new();
    let original = fixture.write("Downloads/Trip/Day 1/notes.txt");
    let outside = fixture.write("outside.txt");
    let link = original.with_file_name("escape.txt");
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    let (_, notice) = take_selection(&fixture.state, vec![fixture.home.join("Downloads/Trip")]);
    assert!(notice.is_none());
    let Outcome::Plan { id, .. } = fixture.command("zip this folder") else { panic!("expected a ZIP preview") };
    let output = fixture.home.join("Downloads/Trip.zip");
    assert!(!output.exists());
    let result = confirm_input(&fixture.state, id).unwrap();
    assert!(result.error.is_some_and(|message| message.contains("escape.txt")));
    assert_eq!(result.done, 0);
    assert!(!result.undoable && !output.exists());
    assert_eq!(fs::read_link(link).unwrap(), outside);
    assert_eq!(fs::read(original).unwrap(), b"data");
}

#[test]
fn finder_selection_bench() {
    let cases = [include_str!("finder_selection_cases.json"), include_str!("finder_selection_wording.json")]
        .into_iter()
        .flat_map(|data| serde_json::from_str::<Vec<Case>>(data).expect("valid Finder selection corpus"));
    let known_failures: BTreeMap<String, KnownFailure> =
        serde_json::from_str(include_str!("finder_selection_known_failures.json")).expect("valid Finder known failures");
    let mut seen_known = std::collections::BTreeSet::new();
    let model_dir = std::env::var_os("VOXI_PLAN_MODEL_DIR")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .filter(|dir| voxi_tiny_native::PLAN_FILES.iter().all(|file| dir.join(file).is_file()));
    let (mut passed, mut known, mut skipped) = (0, 0, 0);
    let mut failures = Vec::new();
    let mut by_cause = BTreeMap::<&str, [usize; 4]>::new();
    let cases: Vec<_> = cases.collect();
    for case in &cases {
        let commands = match &case.command {
            Commands::One(command) => std::slice::from_ref(command),
            Commands::Many(commands) => commands,
        };
        assert!(!commands.is_empty(), "no commands for {}", case.name);
        let totals = by_cause.entry(if case.cause.is_empty() { "original" } else { &case.cause }).or_default();
        for command in commands {
            let label = format!("{} ({command})", case.name);
            let failure = known_failures.get(command).inspect(|_| assert!(seen_known.insert(command.clone())));
            assert!(failure.is_none() || case.known_failure.is_none());
            if case.local_model && model_dir.is_none() {
                skipped += 1;
                totals[3] += 1;
                println!("SKIP {label}: set VOXI_PLAN_MODEL_DIR to a local model package");
                continue;
            }
            let error =
                match (run_case(case, command, model_dir.as_deref().filter(|_| case.local_model)), failure.or(case.known_failure.as_ref()))
                {
                    (Ok(()), None) => {
                        passed += 1;
                        totals[0] += 1;
                        println!("PASS {label}");
                        continue;
                    }
                    (Err(error), Some(failure)) if error.contains(&failure.error_contains) => {
                        known += 1;
                        totals[2] += 1;
                        println!("KNOWN FAIL {label}: {} ({error})", failure.reason);
                        continue;
                    }
                    (Ok(()), Some(_)) => "unexpected pass; remove the known_failure marker".into(),
                    (Err(error), _) => error,
                };
            println!("FAIL {label}: {error}");
            totals[1] += 1;
            failures.push(label);
        }
    }
    assert_eq!(seen_known.len(), known_failures.len(), "stale known failure markers");
    for (cause, [pass, fail, known, skip]) in by_cause {
        println!("  {cause}: {pass} passed, {fail} failed, {known} known, {skip} skipped");
    }
    println!("Finder selection: {passed} passed, {known} known failures, {skipped} skipped, {} failed", failures.len());
    assert!(failures.is_empty(), "failed Finder selection cases: {}", failures.join(", "));
}
