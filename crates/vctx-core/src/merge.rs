//! Three-way merge for concurrent edits.
//!
//! Every `Replace` edit carries the version it was written against
//! (`base_version`). When live content moved in the meantime we merge:
//! `base` = the version both sides started from, `live` = current content,
//! `proposed` = the edit being applied. Clean merges apply transparently
//! (the reference product parity: "if the file changed first, the two versions are
//! combined when possible"); conflicts surface to a reviewer with standard
//! conflict markers, they are never silently resolved.

use crate::{Error, Result};

/// Merge a proposed edit against live content.
///
/// Returns the merged text. On conflict returns
/// [`Error::MergeConflict`] carrying the marked-up text so the reviewer can
/// see exactly what diverged.
pub fn three_way(base: &str, live: &str, proposed: &str) -> Result<String> {
    match diffy::merge(base, live, proposed) {
        Ok(merged) => Ok(merged),
        Err(with_markers) => Err(Error::MergeConflict {
            path: String::new(), // caller fills in the path
            merged: with_markers,
        }),
    }
}

/// Attach the document path to a merge-conflict error.
pub fn with_path(err: Error, path: &str) -> Error {
    match err {
        Error::MergeConflict { merged, .. } => Error::MergeConflict {
            path: path.to_string(),
            merged,
        },
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_op_when_base_equals_live() {
        let merged = three_way("a\nb\nc\n", "a\nb\nc\n", "a\nB\nc\n").unwrap();
        assert_eq!(merged, "a\nB\nc\n");
    }

    #[test]
    fn combines_disjoint_edits() {
        let base = "one\ntwo\nthree\n";
        let live = "ONE\ntwo\nthree\n"; // someone else fixed line 1
        let proposed = "one\ntwo\nTHREE\n"; // our edit touches line 3
        let merged = three_way(base, live, proposed).unwrap();
        assert_eq!(merged, "ONE\ntwo\nTHREE\n");
    }

    #[test]
    fn same_line_edits_conflict_with_markers() {
        let base = "value = 1\n";
        let live = "value = 2\n";
        let proposed = "value = 3\n";
        let err = three_way(base, live, proposed).unwrap_err();
        match err {
            Error::MergeConflict { merged, .. } => {
                assert!(merged.contains("<<<<<<<"));
                assert!(merged.contains(">>>>>>>"));
            }
            other => panic!("expected MergeConflict, got {other:?}"),
        }
    }
}
