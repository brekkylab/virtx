//! Match paths relative to the build context, even when COPY names a subdirectory.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

#[derive(Debug, PartialEq)]
pub(super) enum Selection {
    Include,
    Exclude,
    CheckChildren,
}

pub(super) struct Ignore {
    pub(super) root: PathBuf,
    patterns: GlobSet,
    exceptions: Vec<bool>,
}

impl Ignore {
    pub(super) fn read(root: &Path, dockerfile: Option<&Path>) -> io::Result<Self> {
        let mut path = root.join(".dockerignore");
        if let Some(file) = dockerfile {
            let mut specific = file.as_os_str().to_owned();
            specific.push(".dockerignore");
            if Path::new(&specific).try_exists()? {
                path = specific.into();
            }
        }
        let text = match fs::symlink_metadata(&path) {
            Ok(meta) if !meta.is_file() => {
                return Err(io::Error::other(format!(
                    "{} is not a regular file",
                    path.display()
                )));
            }
            Ok(_) => fs::read_to_string(&path)?,

            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
        };
        Self::parse(root, &text)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))
    }

    fn parse(root: &Path, text: &str) -> io::Result<Self> {
        let mut patterns = GlobSetBuilder::new();
        let mut exceptions = Vec::new();
        for (index, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
            if line.starts_with('#') || line.trim().is_empty() {
                continue;
            }
            let line = line.trim();
            let exception = line.starts_with('!');
            let pattern = line.strip_prefix('!').unwrap_or(line).trim();
            let invalid = |why: String| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("line {}: {why}", index + 1),
                )
            };
            if pattern.is_empty() {
                return Err(invalid("missing pattern after !".into()));
            }
            let mut parts = Vec::new();
            for part in pattern.split('/') {
                match part {
                    "" | "." => {}
                    ".." if parts.last().is_some_and(|p| *p != "..") => {
                        parts.pop();
                    }
                    _ => parts.push(part),
                }
            }
            if parts.is_empty() {
                continue;
            }
            let pattern = parts.join("/");
            patterns.add(
                GlobBuilder::new(&pattern)
                    .literal_separator(true)
                    .backslash_escape(true)
                    .build()
                    .map_err(|e| invalid(e.to_string()))?,
            );
            exceptions.push(exception);
        }
        Ok(Self {
            root: root.to_owned(),
            patterns: patterns.build().map_err(io::Error::other)?,
            exceptions,
        })
    }

    /// The last match on the path or any parent wins. An excluded directory
    /// may still contain a file that a later exception puts back.
    pub(super) fn select(&self, file: &Path) -> Selection {
        use Selection::*;
        let Ok(relative) = file.strip_prefix(&self.root) else {
            return Exclude;
        };
        let Some(last) = relative
            .ancestors()
            .take_while(|p| !p.as_os_str().is_empty())
            .filter_map(|p| self.patterns.matches(p).last().copied())
            .max()
        else {
            return Include;
        };
        if self.exceptions[last] {
            Include
        } else if self.exceptions[last + 1..].contains(&true) {
            CheckChildren
        } else {
            Exclude
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Selection::*;

    #[test]
    fn the_last_matching_rule_on_the_path_or_its_parents_wins() {
        let rules = Ignore::parse(Path::new("ctx"), "\u{feff}# comment\r\n.\n /tmp/ \n*.log\n**/*.key\nsrc/./a?/x[0-9]\n!tmp/keep/\ntmp/keep/private").unwrap();
        for (name, expected) in [
            ("tmp", CheckChildren),
            ("tmp/keep/data", Include),
            ("tmp/keep/private/x", Exclude),
            ("src/tmp/x", Include),
            ("a.log", CheckChildren),
            ("src/a.log", Include),
            ("key.key", CheckChildren),
            ("src/lib/key.key", CheckChildren),
            ("src/ab/x2", CheckChildren),
            ("src/ab/xZ", Include),
            ("file", Include),
        ] {
            assert_eq!(
                rules.select(&Path::new("ctx").join(name)),
                expected,
                "{name}"
            );
        }
        for bad in ["!", "[abc"] {
            assert!(Ignore::parse(Path::new("."), bad).is_err());
        }
    }
}
