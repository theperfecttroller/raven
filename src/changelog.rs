//! What changed in each version: CHANGELOG.md, built into the exe and shown
//! the first time a new version starts.

use crate::update::is_newer;

static TEXT: &str = include_str!("../CHANGELOG.md");

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub version: String,
    /// One line per change; `**bold**` marks are kept for the UI to style.
    pub items: Vec<String>,
}

/// Every version in the changelog, newest first (as written).
pub fn entries() -> Vec<Entry> {
    parse(TEXT)
}

fn parse(text: &str) -> Vec<Entry> {
    let mut out: Vec<Entry> = Vec::new();
    for line in text.lines() {
        if let Some(heading) = line.strip_prefix("## ") {
            let version = heading.split_whitespace().next().unwrap_or("").trim_start_matches('v').to_string();
            out.push(Entry { version, items: Vec::new() });
        } else if let Some(entry) = out.last_mut() {
            if let Some(item) = line.strip_prefix("- ") {
                entry.items.push(item.trim().to_string());
            } else if line.starts_with("  ") && !line.trim().is_empty() {
                // A long item wrapped onto the next line.
                if let Some(last) = entry.items.last_mut() {
                    last.push(' ');
                    last.push_str(line.trim());
                }
            }
        }
    }
    out.retain(|e| !e.version.is_empty() && !e.items.is_empty());
    out
}

/// The entries newer than `seen` up to and including `current`. With no
/// `seen` (a version from before Raven remembered it), just `current`'s.
pub fn since(seen: Option<&str>, current: &str) -> Vec<Entry> {
    pick(entries(), seen, current)
}

fn pick(all: Vec<Entry>, seen: Option<&str>, current: &str) -> Vec<Entry> {
    all.into_iter()
        .filter(|e| !is_newer(&e.version, current))
        .filter(|e| match seen {
            Some(seen) => is_newer(&e.version, seen),
            None => e.version == current,
        })
        .collect()
}

/// Everything up to `current` (Settings → What's new).
pub fn up_to(current: &str) -> Vec<Entry> {
    entries().into_iter().filter(|e| !is_newer(&e.version, current)).collect()
}

/// Splits "**Bold:** rest" into styled pieces: (text, bold).
pub fn pieces(item: &str) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    for (i, part) in item.split("**").enumerate() {
        if !part.is_empty() {
            out.push((part.replace('`', ""), i % 2 == 1));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "# Changelog\n\nIntro text.\n\n## 0.10.0\n\n- **New:** thing\n  that wraps\n- other\n\n## 0.9.1 (not released yet)\n\n- fix\n\n## 0.9.0\n\n- big\n";

    #[test]
    fn parses_and_picks() {
        let all = parse(SAMPLE);
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].items, vec!["**New:** thing that wraps".to_string(), "other".to_string()]);
        assert_eq!(all[1].version, "0.9.1");

        let v = |e: Vec<Entry>| e.into_iter().map(|e| e.version).collect::<Vec<_>>();
        // Updated from 0.9.0 to 0.10.0: both newer entries.
        assert_eq!(v(pick(all.clone(), Some("0.9.0"), "0.10.0")), ["0.10.0", "0.9.1"]);
        // Running 0.9.1: nothing from the future.
        assert_eq!(v(pick(all.clone(), Some("0.9.0"), "0.9.1")), ["0.9.1"]);
        // Nothing new.
        assert!(pick(all.clone(), Some("0.10.0"), "0.10.0").is_empty());
        // Didn't know what was seen: only this version.
        assert_eq!(v(pick(all, None, "0.9.1")), ["0.9.1"]);
    }

    #[test]
    fn bold_pieces() {
        assert_eq!(pieces("**Keep:** a `thing`"), vec![("Keep:".to_string(), true), (" a thing".to_string(), false)]);
    }

    /// The real file parses and has the version being built.
    #[test]
    fn real_changelog_has_this_version() {
        let all = entries();
        assert!(!all.is_empty());
        let current = env!("CARGO_PKG_VERSION");
        assert!(all.iter().any(|e| e.version == current), "CHANGELOG.md has no entry for {current}");
    }
}
