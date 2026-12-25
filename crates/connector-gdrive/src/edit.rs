//! Partial edits of a text file's content, applied platform-side so the
//! model never sends the whole file (gdrive-rename-and-partial-edit D3).

/// Most line numbers listed when an old text is found more than once.
const MAX_LINES_LISTED: usize = 10;

/// One replacement: `old_text` → `new_text`, once unless `replace_all`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Edit {
    pub old_text: String,
    pub new_text: String,
    pub replace_all: bool,
}

/// Why the edits were not applied. `index` is 1-based (the n-th edit).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EditError {
    EmptyOldText {
        index: usize,
    },
    NotFound {
        index: usize,
    },
    NotUnique {
        index: usize,
        count: usize,
        lines: Vec<usize>,
    },
}

impl EditError {
    /// The model-facing message; it always says the file is unchanged.
    pub(crate) fn message(&self) -> String {
        match self {
            Self::EmptyOldText { index } => format!(
                "edit {index}: `old_text` is empty; give the exact text to replace. The file \
                 was not changed"
            ),
            Self::NotFound { index } => format!(
                "edit {index}: `old_text` was not found in the file. Check the exact text \
                 first with read_file and `match` (a keyword from that line); whitespace and \
                 punctuation must match. No edit was applied and the file was not changed"
            ),
            Self::NotUnique {
                index,
                count,
                lines,
            } => {
                let listed: Vec<String> = lines.iter().map(ToString::to_string).collect();
                let more = if *count > lines.len() { ", ..." } else { "" };
                format!(
                    "edit {index}: `old_text` occurs {count} times (lines {}{more}). Make \
                     `old_text` longer so it occurs once, or set `replace_all` to replace \
                     every occurrence. No edit was applied and the file was not changed",
                    listed.join(", ")
                )
            }
        }
    }
}

/// Text as compared and written back: no leading BOM, LF line ends.
pub(crate) fn normalize(text: &str) -> String {
    text.strip_prefix('\u{feff}')
        .unwrap_or(text)
        .replace("\r\n", "\n")
}

/// Applies `edits` in order to `text` (each to the result of the previous
/// ones). Returns the new text and how many replacements each edit made,
/// or the first failure, in which case nothing is applied.
pub(crate) fn apply_edits(text: &str, edits: &[Edit]) -> Result<(String, Vec<usize>), EditError> {
    let mut current = normalize(text);
    let mut counts = Vec::with_capacity(edits.len());
    for (i, edit) in edits.iter().enumerate() {
        let index = i + 1;
        let old = normalize(&edit.old_text);
        let new = normalize(&edit.new_text);
        if old.is_empty() {
            return Err(EditError::EmptyOldText { index });
        }
        let starts: Vec<usize> = current.match_indices(&old).map(|(at, _)| at).collect();
        match starts.len() {
            0 => return Err(EditError::NotFound { index }),
            1 => {}
            n if !edit.replace_all => {
                let lines = starts
                    .iter()
                    .take(MAX_LINES_LISTED)
                    .map(|&at| line_of(&current, at))
                    .collect();
                return Err(EditError::NotUnique {
                    index,
                    count: n,
                    lines,
                });
            }
            _ => {}
        }
        counts.push(starts.len());
        current = current.replace(&old, &new);
    }
    Ok((current, counts))
}

/// 1-based line number of byte offset `at`.
fn line_of(text: &str, at: usize) -> usize {
    text[..at].matches('\n').count() + 1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(old: &str, new: &str) -> Edit {
        Edit {
            old_text: old.into(),
            new_text: new.into(),
            replace_all: false,
        }
    }

    #[test]
    fn replaces_a_unique_line() {
        let text = "樣品 提示詞庫（分類彙整文件）\n建立時間：2026-11-18\n";
        let (out, counts) =
            apply_edits(text, &[edit("樣品 提示詞庫", "追蹤事項 提示詞庫")]).unwrap();
        assert_eq!(
            out,
            "追蹤事項 提示詞庫（分類彙整文件）\n建立時間：2026-11-18\n"
        );
        assert_eq!(counts, [1]);
    }

    #[test]
    fn edits_apply_in_order_on_the_previous_result() {
        let text = "a\nb\n";
        let (out, counts) = apply_edits(text, &[edit("a", "x"), edit("x\nb", "x\nb\nc")]).unwrap();
        assert_eq!(out, "x\nb\nc\n");
        assert_eq!(counts, [1, 1]);
    }

    #[test]
    fn replace_all_replaces_every_occurrence() {
        let text = "樣品 A\n樣品 B\n樣品 C\n";
        let (out, counts) = apply_edits(
            text,
            &[Edit {
                old_text: "樣品 ".into(),
                new_text: String::new(),
                replace_all: true,
            }],
        )
        .unwrap();
        assert_eq!(out, "A\nB\nC\n");
        assert_eq!(counts, [3]);
    }

    #[test]
    fn not_found_reports_the_edit_and_applies_nothing() {
        let err = apply_edits("a\nb\n", &[edit("a", "x"), edit("zzz", "y")]).unwrap_err();
        assert_eq!(err, EditError::NotFound { index: 2 });
        let msg = err.message();
        assert!(msg.contains("edit 2") && msg.contains("match"), "{msg}");
        assert!(msg.contains("not changed"), "{msg}");
    }

    #[test]
    fn not_unique_lists_count_and_lines() {
        let err = apply_edits("x\nT1\ny\nT1\nT1\n", &[edit("T1", "T9")]).unwrap_err();
        assert_eq!(
            err,
            EditError::NotUnique {
                index: 1,
                count: 3,
                lines: vec![2, 4, 5]
            }
        );
        let msg = err.message();
        assert!(msg.contains("3 times") && msg.contains("2, 4, 5"), "{msg}");
        assert!(msg.contains("replace_all"), "{msg}");
    }

    #[test]
    fn not_unique_lists_at_most_ten_lines() {
        let text = "k\n".repeat(12);
        let EditError::NotUnique { count, lines, .. } =
            apply_edits(&text, &[edit("k", "v")]).unwrap_err()
        else {
            panic!("expected NotUnique");
        };
        assert_eq!(count, 12);
        assert_eq!(lines.len(), 10);
        assert!(
            EditError::NotUnique {
                index: 1,
                count,
                lines
            }
            .message()
            .contains(", ...")
        );
    }

    #[test]
    fn empty_old_text_is_refused() {
        assert_eq!(
            apply_edits("a", &[edit("", "x")]).unwrap_err(),
            EditError::EmptyOldText { index: 1 }
        );
    }

    #[test]
    fn bom_and_crlf_are_normalized() {
        let text = "\u{feff}line one\r\nline two\r\n";
        let (out, _) = apply_edits(text, &[edit("one\nline two", "1\nline 2")]).unwrap();
        assert_eq!(out, "line 1\nline 2\n");
        // The model may copy the BOM or CRLF into its own texts too.
        let (out, _) = apply_edits(text, &[edit("\u{feff}line one\r\n", "first\r\n")]).unwrap();
        assert_eq!(out, "first\nline two\n");
    }

    #[test]
    fn empty_new_text_deletes() {
        let (out, _) = apply_edits("keep\ndrop me\nkeep\n", &[edit("drop me\n", "")]).unwrap();
        assert_eq!(out, "keep\nkeep\n");
    }
}
