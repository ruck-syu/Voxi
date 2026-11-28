//! Loading and caching the optional local plan model.
use std::fmt::Display;
use std::path::{Path, PathBuf};

/// Reuse a successful load only for the same directory. Failed loads can be retried.
pub fn get_or_load<'a, T>(
    slot: &'a mut Option<(PathBuf, T)>,
    dir: &Path,
    load: impl FnOnce(&Path) -> Result<T, String>,
) -> Result<&'a mut T, String> {
    if slot.as_ref().is_some_and(|(cached, _)| cached != dir) {
        *slot = None;
    }
    if slot.is_none() {
        *slot = Some((dir.to_owned(), load(dir)?));
    }
    Ok(&mut slot.as_mut().expect("slot was just filled").1)
}

/// Loads a model package from a resolved directory, logging the outcome.
pub fn load_from_dir<T, E: Display>(
    dir: &Path,
    label: &str,
    package_id: &str,
    load: impl FnOnce(&Path) -> Result<T, E>,
) -> Result<T, String> {
    let loaded = load(dir).map_err(|e| e.to_string());
    match &loaded {
        Ok(_) => eprintln!("Voxi: loaded {package_id}"),
        Err(error) => eprintln!("Voxi: {label} unavailable: {error}"),
    }
    loaded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_load_is_retried_and_a_success_is_cached() {
        let mut slot = None;
        let dir = Path::new("model");
        let attempts = std::cell::Cell::new(0);
        let load = |_: &Path| {
            attempts.set(attempts.get() + 1);
            if attempts.get() < 3 { Err("unavailable".to_string()) } else { Ok(7) }
        };
        assert_eq!(get_or_load(&mut slot, dir, load).err(), Some("unavailable".to_string()));
        assert!(slot.is_none());
        assert_eq!(get_or_load(&mut slot, dir, load).err(), Some("unavailable".to_string()));
        assert!(slot.is_none());
        assert_eq!(*get_or_load(&mut slot, dir, load).unwrap(), 7);
        assert_eq!(attempts.get(), 3);
        assert_eq!(*get_or_load(&mut slot, dir, load).unwrap(), 7);
        assert_eq!(attempts.get(), 3); // cached Ok is reused
    }

    #[test]
    fn switching_directories_discards_the_previous_load() {
        let mut slot = Some((PathBuf::from("first"), 7));
        let second = Path::new("second");
        let err = get_or_load(&mut slot, second, |_| Err("unavailable".into())).unwrap_err();
        assert_eq!(err, "unavailable");
        assert!(slot.is_none());
        assert_eq!(*get_or_load(&mut slot, second, |_| Ok(8)).unwrap(), 8);
        assert_eq!(slot, Some((second.to_owned(), 8)));
    }
}
