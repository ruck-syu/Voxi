#[test]
fn suggested_examples_parse() {
    let list: Vec<String> = serde_json::from_str(include_str!("../../../src/examples.json")).unwrap();
    for ex in list {
        let (rest, when) = crate::scheduler::extract_schedule(&ex, chrono::Local::now()).unwrap();
        let timed = ex.contains(" every ") || ex.contains(" at ");
        assert_eq!(when.is_some(), timed, "{ex}: schedule");
        assert!(crate::parse::parse(&rest).is_ok(), "{ex}: doesn't parse");
    }
}

#[test]
fn curated_suggestions_parse_and_scope() {
    #[derive(serde::Deserialize)]
    struct Entry {
        text: String,
    }
    #[derive(serde::Deserialize)]
    struct Catalog {
        scoped: Vec<Entry>,
        global: Vec<Entry>,
    }
    let catalog: Catalog = serde_json::from_str(include_str!("../../../src/suggestions.json")).unwrap();
    for entry in &catalog.global {
        assert!(crate::parse::parse(&entry.text).is_ok(), "{}: doesn't parse", entry.text);
        let (_, uses_scope) = crate::scope::prepare(&entry.text, None).unwrap_or_else(|e| panic!("{}: {e}", entry.text));
        assert!(!uses_scope, "{}: unexpected scope use", entry.text);
    }
    let dir = tempfile::tempdir().unwrap();
    let home = crate::fsx::canonical(dir.path());
    for folder in ["Desktop", "Downloads", "Documents", "Pictures"] {
        std::fs::create_dir(home.join(folder)).unwrap();
    }
    let trip = home.join("Downloads/Trip");
    std::fs::create_dir_all(&trip).unwrap();
    let selected = [trip.join("beach.jpg"), trip.join("sunset.png"), trip.join("ticket.pdf")];
    for path in &selected {
        std::fs::write(path, b"demo").unwrap();
    }
    let roots = crate::fsx::Roots::new(&home, None, &[]);
    let (paths, _) = crate::finder_selection::accept(&roots, selected.to_vec()).unwrap();
    let snapshot = crate::scope::Snapshot::capture(paths, crate::finder_selection::LABEL.into()).unwrap();
    for entry in &catalog.scoped {
        let (_, uses_scope) = crate::scope::prepare(&entry.text, Some(&snapshot)).unwrap_or_else(|e| panic!("{}: {e}", entry.text));
        assert!(uses_scope, "{}: didn't use scope", entry.text);
    }
}
