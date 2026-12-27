use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
};

pub(crate) const MAX_ARCHIVE_ENTRIES: usize = 10_000;
const MAX_PATH_BYTES: usize = 1024;
const MAX_DEPTH: usize = 64;

// This is a portable archive policy, not a claim that every OS reserves all these names.
pub(crate) fn valid_component(name: &str) -> bool {
    if name.is_empty()
        || name.len() > 255
        || name.ends_with(['.', ' '])
        || name.contains(['/', '\\', ':', '<', '>', '"', '|', '?', '*'])
        || name.chars().any(char::is_control)
    {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
    ) {
        return false;
    }
    !stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|n| {
            matches!(
                n,
                "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

#[derive(PartialEq)]
enum Kind {
    Parent,
    Directory,
    File,
}

#[derive(Default)]
pub(crate) struct EntryNames {
    seen: BTreeMap<String, (String, Kind)>,
}

impl EntryNames {
    pub(crate) fn reserve(
        &mut self,
        root: &Path,
        name: &str,
        directory: bool,
    ) -> io::Result<PathBuf> {
        let name = if directory {
            name.strip_suffix('/').unwrap_or(name)
        } else {
            name
        };
        if name.len() > MAX_PATH_BYTES
            || name.split('/').count() > MAX_DEPTH
            || !name.split('/').all(valid_component)
        {
            return Err(io::Error::other("invalid archive path"));
        }
        let mut prefix = String::new();
        for part in name.split('/') {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            let leaf = prefix == name;
            let key = prefix.to_lowercase().to_uppercase();
            if let Some((original, kind)) = self.seen.get_mut(&key) {
                if original != &prefix
                    || *kind == Kind::File
                    || (leaf && (!directory || *kind != Kind::Parent))
                {
                    return Err(io::Error::other("duplicate or ambiguous archive path"));
                }
                if leaf {
                    *kind = Kind::Directory;
                }
            } else {
                if self.seen.len() >= MAX_ARCHIVE_ENTRIES {
                    return Err(io::Error::other("too many extracted paths"));
                }
                let kind = if !leaf {
                    Kind::Parent
                } else if directory {
                    Kind::Directory
                } else {
                    Kind::File
                };
                self.seen.insert(key, (prefix.clone(), kind));
            }
        }
        Ok(root.join(name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{SEED, cases};

    #[test]
    fn portable_components_and_device_names() {
        for name in [
            "",
            ".",
            "..",
            "file.",
            "file ",
            "dir .",
            "a:b",
            "a/b",
            "a\\b",
            "CON",
            "prn",
            "Aux.txt",
            "CONIN$",
            "conout$.otf",
            "CLOCK$",
            "CON .ttf",
            "NUL..ttf",
        ] {
            assert!(!valid_component(name), "{name:?}");
        }
        for prefix in ["CoM", "lpt"] {
            for digit in "0123456789¹²³".chars() {
                for suffix in ["", ".ttf", " .otf", "..txt"] {
                    let name = format!("{prefix}{digit}{suffix}");
                    assert!(!valid_component(&name), "{name:?}");
                }
            }
        }
        for control in (0..=127).map(char::from).filter(|c| c.is_control()) {
            assert!(!valid_component(&format!("A{control}.ttf")), "{control:?}");
        }
        assert!(valid_component(&"a".repeat(255)));
        assert!(!valid_component(&"a".repeat(256)));
        for name in ["Com10.ttf", "AUXiliary.otf", "宋体.ttc", ".metadata"] {
            assert!(valid_component(name), "{name:?}");
        }
    }

    #[test]
    fn portable_names_have_unique_case_independent_destinations() {
        let root = Path::new("out");
        for (case, value) in cases(2048) {
            let name = format!("Family{value:x}/Regular-{case}.ttf");
            let mut names = EntryNames::default();
            let path = names.reserve(root, &name, false);
            assert_eq!(
                path.ok(),
                Some(root.join(&name)),
                "seed={SEED:#x} case={case} {name}"
            );
            for alias in [name.clone(), name.to_uppercase(), name.to_lowercase()] {
                assert!(
                    names.reserve(root, &alias, false).is_err(),
                    "seed={SEED:#x} case={case} {alias}"
                );
            }
        }
        for (first, second) in [
            ("É.ttf", "é.ttf"),
            ("Straße.ttf", "STRASSE.ttf"),
            ("σ.ttf", "ς.ttf"),
            ("A/a.ttf", "a/b.otf"),
        ] {
            let mut names = EntryNames::default();
            assert!(names.reserve(root, first, false).is_ok(), "{first}");
            assert!(names.reserve(root, second, false).is_err(), "{second}");
        }
    }

    #[test]
    fn directories_are_distinct_from_files_and_implicit_parents() -> io::Result<()> {
        let root = Path::new("out");
        let mut names = EntryNames::default();
        names.reserve(root, "family/a.ttf", false)?;
        names.reserve(root, "family/", true)?;
        names.reserve(root, "family/b.ttf", false)?;
        for name in [
            "family",
            "family/a.ttf/more",
            "family//c.ttf",
            "family/./c.ttf",
            "font.ttf/",
        ] {
            assert!(names.reserve(root, name, false).is_err(), "{name}");
        }
        assert!(names.reserve(root, "family/", true).is_err());
        assert!(names.reserve(root, &"a/".repeat(65), true).is_err());
        Ok(())
    }

    #[test]
    fn path_byte_limit_is_independent_of_depth_and_component_limits() -> io::Result<()> {
        let root = Path::new("out");
        let path = format!("{}b", format!("{}/", "a".repeat(255)).repeat(4));
        assert_eq!(path.len(), MAX_PATH_BYTES + 1);
        assert!(EntryNames::default().reserve(root, &path, false).is_err());
        let at_limit = &path[1..];
        EntryNames::default().reserve(root, at_limit, false)?;
        Ok(())
    }
}
