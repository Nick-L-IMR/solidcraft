//! Personal design shortcuts, kept in pin order for each library folder.

use std::path::{Component, Path};

use super::{Entry, Kind};
use crate::prefs::Prefs;

fn relative_design(path: &Path) -> bool {
    path.components().all(|part| matches!(part, Component::Normal(_))) && Kind::of(path) == Some(Kind::Design)
}

pub(super) fn contains(prefs: &Prefs, root: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(root) else { return false };
    prefs.library_pins.get(root).is_some_and(|pins| pins.iter().any(|pin| pin == relative))
}

/// Toggle a design's pin and return its new state. A removed or renamed design can still be unpinned.
pub(super) fn toggle(prefs: &mut Prefs, root: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(root) else { return false };
    // Preferences are JSON. Only store paths that can make the round trip.
    if root.to_str().is_none() || relative.to_str().is_none() || !relative_design(relative) {
        return false;
    }
    let pins = prefs.library_pins.entry(root.to_owned()).or_default();
    if let Some(index) = pins.iter().position(|pin| pin == relative) {
        pins.remove(index);
        if pins.is_empty() {
            prefs.library_pins.remove(root);
        }
        false
    } else {
        pins.push(relative.to_owned());
        true
    }
}

/// Rendering a pin never reads the disk. Opening or inserting it uses the library's normal file action.
pub(super) fn entries(prefs: &Prefs, root: &Path) -> Vec<Entry> {
    prefs
        .library_pins
        .get(root)
        .into_iter()
        .flatten()
        .filter(|pin| relative_design(pin))
        .map(|pin| Entry { path: root.join(pin), name: pin.display().to_string(), kind: Kind::Design, count: 0, modified: None })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pins_survive_reload_and_disambiguate_designs_without_reading_the_disk() {
        let root = Path::new("library");
        let left = root.join("left").join("part.sc");
        let right = root.join("right").join("part.sc");
        let mut prefs: Prefs = serde_json::from_str("{}").unwrap();
        assert!(entries(&prefs, root).is_empty());
        assert!(toggle(&mut prefs, root, &left));
        assert!(toggle(&mut prefs, root, &right));
        assert!(!toggle(&mut prefs, root, &root.join("../outside.sc")));
        let mut prefs: Prefs = serde_json::from_value(serde_json::to_value(prefs).unwrap()).unwrap();
        assert!(contains(&prefs, root, &left));
        assert!(entries(&prefs, Path::new("other")).is_empty());
        let pinned = entries(&prefs, root);
        assert_eq!([&pinned[0].path, &pinned[1].path], [&left, &right]);
        assert_ne!(pinned[0].name, pinned[1].name);
        assert!(!toggle(&mut prefs, root, &left));
        assert!(!contains(&prefs, root, &left));
        assert!(contains(&prefs, root, &right));
    }
}
