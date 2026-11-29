use super::*;
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    path::{Component, Path},
    process::Command,
};

// A generated 1×1 RGB PNG. The PDF and image tools need decodable input.
const PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d, 0x49, 0x48, 0x44, 0x52, 0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0, 0x90,
    0x77, 0x53, 0xde, 0, 0, 0, 0x0c, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x70, 0x2a, 0x9f, 9, 0, 2, 0x51, 1, 0x53, 0x0b, 0xb3, 0x9a,
    0xb0, 0, 0, 0, 0, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    name: String,
    files: Vec<String>,
    #[serde(default)]
    directories: Vec<String>,
    selected: Vec<String>,
    command: String,
    selection_notice: Option<String>,
    #[serde(default)]
    local_model: bool,
    known_failure: Option<KnownFailure>,
    expect: Expected,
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
    },
    Problem {
        problem: String,
    },
    NotUnderstood {
        not_understood: String,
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
    Ok(entries)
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
            let output = Command::new("/usr/bin/unzip").arg("-Z1").arg(home.join(path)).output().map_err(|e| e.to_string())?;
            let listing = String::from_utf8_lossy(&output.stdout);
            // ditto may preserve Finder metadata as AppleDouble entries.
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
        _ => {}
    }
    Ok(Some(bytes.clone()))
}

fn run_case(case: &Case, model_dir: Option<&Path>) -> Result<(), String> {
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
    let outcome = plan_command(&case.command, 1, None, model_dir);
    check_layout("after preview", &before, &layout(home, true)?)?;
    let (plan, remove, add) = match (&case.expect, &outcome) {
        (Expected::Changes { plan, remove, add }, _) => (plan, remove, add),
        (Expected::Problem { problem }, Outcome::Problem { message }) if message.contains(problem) => {
            return check_refusal(&fixture.state);
        }
        (Expected::NotUnderstood { not_understood }, Outcome::NotUnderstood { text }) if text == not_understood => {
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
        || items
            .iter()
            .zip(plan)
            .any(|(item, (kind, primary, detail))| item.kind != *kind || item.primary != *primary || !item.detail.contains(detail))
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
            check_path(path, true);
            expected.insert(path.clone(), expected_entry(kind, path, home, &before, &after)?);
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
    check_layout("after undo", &original, &layout(home, false)?)?;
    result_check
}

fn check_refusal(state: &AppState) -> Result<(), String> {
    if state.pending.lock().unwrap().is_none() { Ok(()) } else { Err("refusal left a pending preview".into()) }
}

#[test]
fn finder_selection_bench() {
    let cases: Vec<Case> = serde_json::from_str(include_str!("finder_selection_cases.json")).expect("valid Finder selection corpus");
    let model_dir = std::env::var_os("VOXI_PLAN_MODEL_DIR")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .filter(|dir| voxi_tiny_native::PLAN_FILES.iter().all(|file| dir.join(file).is_file()));
    let (mut passed, mut known, mut skipped) = (0, 0, 0);
    let mut failures = Vec::new();
    for case in &cases {
        let label = format!("{} ({})", case.name, case.command);
        if case.local_model && model_dir.is_none() {
            skipped += 1;
            println!("SKIP {label}: set VOXI_PLAN_MODEL_DIR to a local model package");
            continue;
        }
        let error = match (run_case(case, model_dir.as_deref().filter(|_| case.local_model)), &case.known_failure) {
            (Ok(()), None) => {
                passed += 1;
                println!("PASS {label}");
                continue;
            }
            (Err(error), Some(failure)) if error.contains(&failure.error_contains) => {
                known += 1;
                println!("KNOWN FAIL {label}: {} ({error})", failure.reason);
                continue;
            }
            (Ok(()), Some(_)) => "unexpected pass; remove the known_failure marker".into(),
            (Err(error), _) => error,
        };
        println!("FAIL {label}: {error}");
        failures.push(case.name.as_str());
    }
    println!("Finder selection: {passed} passed, {known} known failures, {skipped} skipped, {} failed", failures.len());
    assert!(failures.is_empty(), "failed Finder selection cases: {}", failures.join(", "));
}
