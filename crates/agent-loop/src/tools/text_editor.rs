//! The `str_replace_based_edit_tool` tool (`text_editor_20250728`): view,
//! create and edit files in the run's sandbox.
//!
//! Every file operation is a small POSIX `sh` script executed in the
//! container. Paths are passed as argv (`"$1"`), never interpolated into the
//! script, and file contents travel through stdin. A path must be absolute
//! and lie under `/workspace` both lexically (checked here, before the
//! container is started) and after resolving symlinks with `realpath -m`
//! inside the container (checked by the script, which then operates on the
//! resolved path). The edit logic (`str_replace` / `insert`) runs on the
//! platform side: the file is read, changed in memory and written back.

use agents_core::tool::{Tool, ToolCategory, ToolContext, ToolFatal, ToolOutput};
use agents_core::workspace_file::{self, run_script};
use async_trait::async_trait;
use serde_json::{Map, Value, json};

use super::cap_output;

const NAME: &str = "str_replace_based_edit_tool";

/// Largest file `str_replace` / `insert` will edit and `view` will read.
pub const MAX_FILE_BYTES: usize = 10 * 1024 * 1024;

/// Lines of context shown around an edit.
const SNIPPET_CONTEXT: usize = 4;

/// `view`: first stdout line is `dir` or `file`, followed by a `find`
/// listing (`<type> <path>` per line, hidden entries pruned) or the file.
const VIEW_BODY: &str = r#"if [ -d "$p" ]; then
  printf 'dir\n'
  exec find "$p" -mindepth 1 -maxdepth 2 -name '.*' -prune -o -printf '%y %p\n'
fi
[ -e "$p" ] || exit 72
[ -f "$p" ] || exit 74
printf 'file\n'
exec cat -- "$p"
"#;

/// Read a regular file for editing.
const READ_BODY: &str = r#"[ -e "$p" ] || exit 72
[ -d "$p" ] && exit 73
[ -f "$p" ] || exit 74
exec cat -- "$p"
"#;

/// Write stdin to the file. `$2` is `create` (parents are created, the file
/// may exist) or `edit` (the file must exist). Prints `1` if the file
/// existed before, `0` otherwise.
const WRITE_BODY: &str = r#"[ -d "$p" ] && exit 73
existed=0
if [ -e "$p" ]; then
  [ -f "$p" ] || exit 74
  existed=1
elif [ "$2" = edit ]; then
  exit 72
fi
mkdir -p -- "$(dirname -- "$p")" || exit 1
cat > "$p" || exit 1
printf '%s' "$existed"
"#;

/// Anthropic-defined text editor client tool.
#[derive(Debug, Clone, Copy, Default)]
pub struct TextEditorTool;

#[async_trait]
impl Tool for TextEditorTool {
    fn category(&self) -> ToolCategory {
        ToolCategory::Files
    }

    fn name(&self) -> &str {
        NAME
    }

    fn definition(&self) -> Value {
        json!({"type": "text_editor_20250728", "name": NAME})
    }

    fn uses_sandbox(&self) -> bool {
        true
    }

    async fn call(&self, ctx: &ToolContext<'_>, input: Value) -> Result<ToolOutput, ToolFatal> {
        let command = match parse_input(&input) {
            Ok(c) => c,
            Err(msg) => return Ok(ToolOutput::error(msg)),
        };
        let out = match command {
            Command::View { path, range } => view(ctx, path, range).await?,
            Command::Create { path, text } => create(ctx, path, text).await?,
            Command::StrReplace { path, old, new } => str_replace(ctx, path, old, new).await?,
            Command::Insert { path, line, text } => insert(ctx, path, line, text).await?,
        };
        Ok(ToolOutput {
            content: cap_output(out.content, ctx.max_result_bytes, false),
            is_error: out.is_error,
        })
    }
}

// ---------------------------------------------------------------------------
// Input
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
enum Command<'a> {
    View {
        path: &'a str,
        range: Option<(usize, Option<usize>)>,
    },
    Create {
        path: &'a str,
        text: &'a str,
    },
    StrReplace {
        path: &'a str,
        old: &'a str,
        new: &'a str,
    },
    Insert {
        path: &'a str,
        line: usize,
        text: &'a str,
    },
}

fn parse_input(input: &Value) -> Result<Command<'_>, String> {
    let Some(obj) = input.as_object() else {
        return Err("invalid input: expected an object with `command` and `path`".to_owned());
    };
    let command = match obj.get("command") {
        Some(Value::String(c)) => c.as_str(),
        Some(_) => return Err("invalid input: `command` must be a string".to_owned()),
        None => return Err("invalid input: missing required parameter `command`".to_owned()),
    };
    if command == "undo_edit" {
        return Err(
            "undo_edit is not supported by this version of the tool; use str_replace to revert \
             the change"
                .to_owned(),
        );
    }
    if !matches!(command, "view" | "create" | "str_replace" | "insert") {
        return Err(format!(
            "invalid input: unknown command `{command}`; expected one of view, create, \
             str_replace, insert"
        ));
    }
    let path = required_str(obj, "path")?;
    check_path(path)?;
    match command {
        "view" => Ok(Command::View {
            path,
            range: parse_view_range(obj.get("view_range"))?,
        }),
        "create" => Ok(Command::Create {
            path,
            text: required_str(obj, "file_text")?,
        }),
        "str_replace" => {
            let old = required_str(obj, "old_str")?;
            if old.is_empty() {
                return Err("invalid input: `old_str` must not be empty".to_owned());
            }
            let new = match obj.get("new_str") {
                None | Some(Value::Null) => "",
                Some(Value::String(s)) => s,
                Some(_) => return Err("invalid input: `new_str` must be a string".to_owned()),
            };
            Ok(Command::StrReplace { path, old, new })
        }
        _ => {
            let line = match obj.get("insert_line") {
                Some(v) => v
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or_else(|| {
                        "invalid input: `insert_line` must be a non-negative integer (0 inserts at \
                     the beginning of the file)"
                            .to_owned()
                    })?,
                None => {
                    return Err(
                        "invalid input: missing required parameter `insert_line`".to_owned()
                    );
                }
            };
            Ok(Command::Insert {
                path,
                line,
                text: required_str(obj, "insert_text")?,
            })
        }
    }
}

fn required_str<'a>(obj: &'a Map<String, Value>, key: &str) -> Result<&'a str, String> {
    match obj.get(key) {
        Some(Value::String(s)) => Ok(s),
        Some(_) => Err(format!("invalid input: `{key}` must be a string")),
        None => Err(format!("invalid input: missing required parameter `{key}`")),
    }
}

/// `[start, end]`, 1-based and inclusive; `end == -1` means the last line.
fn parse_view_range(v: Option<&Value>) -> Result<Option<(usize, Option<usize>)>, String> {
    const MSG: &str = "invalid input: `view_range` must be [start_line, end_line] with \
                       1-based line numbers (end_line -1 means the end of the file)";
    let arr = match v {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Array(a)) if a.len() == 2 => a,
        Some(_) => return Err(MSG.to_owned()),
    };
    let (Some(start), Some(end)) = (arr[0].as_i64(), arr[1].as_i64()) else {
        return Err(MSG.to_owned());
    };
    let start = usize::try_from(start)
        .ok()
        .filter(|s| *s >= 1)
        .ok_or_else(|| MSG.to_owned())?;
    let end = match end {
        -1 => None,
        e => {
            let e = usize::try_from(e).map_err(|_| MSG.to_owned())?;
            if e < start {
                return Err(format!(
                    "invalid input: `view_range` end line {e} is before start line {start}"
                ));
            }
            Some(e)
        }
    };
    Ok(Some((start, end)))
}

/// Lexical check of a `path` input (see [`workspace_file::check_path`]).
fn check_path(path: &str) -> Result<(), String> {
    workspace_file::check_path(path, "path")
}

/// Read a file as UTF-8 text for editing.
async fn read_text(
    ctx: &ToolContext<'_>,
    path: &str,
) -> Result<Result<String, ToolOutput>, ToolFatal> {
    let out = match run_script(ctx, READ_BODY, path, &[], None, MAX_FILE_BYTES + 1).await? {
        Ok(out) => out,
        Err(e) => return Ok(Err(e)),
    };
    if out.truncated || out.stdout.len() > MAX_FILE_BYTES {
        return Ok(Err(ToolOutput::error(format!(
            "{path} is larger than {} MiB and cannot be edited with this tool; use bash instead",
            MAX_FILE_BYTES / (1024 * 1024)
        ))));
    }
    match String::from_utf8(out.stdout) {
        Ok(s) => Ok(Ok(s)),
        Err(_) => Ok(Err(ToolOutput::error(format!(
            "{path} is not UTF-8 text and cannot be edited with this tool; use bash instead"
        )))),
    }
}

/// Write `contents` to `path`; returns whether the file existed before.
async fn write_text(
    ctx: &ToolContext<'_>,
    path: &str,
    contents: &str,
    mode: &str,
) -> Result<Result<bool, ToolOutput>, ToolFatal> {
    let out = match run_script(
        ctx,
        WRITE_BODY,
        path,
        &[mode],
        Some(contents.as_bytes().to_vec()),
        1024,
    )
    .await?
    {
        Ok(out) => out,
        Err(e) => return Ok(Err(e)),
    };
    Ok(Ok(out.stdout.trim_ascii() == b"1"))
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

async fn view(
    ctx: &ToolContext<'_>,
    path: &str,
    range: Option<(usize, Option<usize>)>,
) -> Result<ToolOutput, ToolFatal> {
    let out = match run_script(ctx, VIEW_BODY, path, &[], None, MAX_FILE_BYTES).await? {
        Ok(out) => out,
        Err(e) => return Ok(e),
    };
    let (kind, rest) = match out.stdout.iter().position(|b| *b == b'\n') {
        Some(i) => (&out.stdout[..i], &out.stdout[i + 1..]),
        None => (&out.stdout[..], &[][..]),
    };
    match kind {
        b"dir" => {
            if range.is_some() {
                return Ok(ToolOutput::error(format!(
                    "{path} is a directory; `view_range` is only supported for files"
                )));
            }
            Ok(ToolOutput::ok(format_listing(path, rest, out.truncated)))
        }
        b"file" => Ok(format_file_view(path, rest, range, out.truncated)),
        _ => Ok(ToolOutput::error(format!(
            "unexpected output while viewing {path}"
        ))),
    }
}

fn format_listing(path: &str, raw: &[u8], truncated: bool) -> String {
    let raw = String::from_utf8_lossy(raw);
    let mut entries: Vec<String> = raw
        .lines()
        .filter_map(|l| l.split_once(' '))
        .map(|(kind, p)| {
            if kind == "d" {
                format!("{p}/")
            } else {
                p.to_owned()
            }
        })
        .collect();
    entries.sort();
    let mut s =
        format!("Files and directories up to 2 levels deep in {path}, excluding hidden items:\n");
    if entries.is_empty() {
        s.push_str("(empty directory)\n");
    }
    for e in entries {
        s.push_str(&e);
        s.push('\n');
    }
    if truncated {
        s.push_str(super::TRUNCATION_NOTE);
    }
    s
}

/// The image format of `raw`, judged by its leading bytes (not the file
/// name): PNG, JPEG, GIF or WebP.
fn image_kind(raw: &[u8]) -> Option<&'static str> {
    if raw.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("PNG")
    } else if raw.starts_with(b"\xff\xd8\xff") {
        Some("JPEG")
    } else if raw.starts_with(b"GIF87a") || raw.starts_with(b"GIF89a") {
        Some("GIF")
    } else if raw.len() >= 12 && raw.starts_with(b"RIFF") && &raw[8..12] == b"WEBP" {
        Some("WebP")
    } else {
        None
    }
}

fn format_file_view(
    path: &str,
    raw: &[u8],
    range: Option<(usize, Option<usize>)>,
    truncated: bool,
) -> ToolOutput {
    // sandbox-preinstalled-tools D7: the model cannot see images, and a
    // generic "binary file" error made it retry the view.
    if let Some(kind) = image_kind(raw) {
        return ToolOutput::error(format!(
            "{path} is a {kind} image. You cannot see images: this tool shows text files only and \
             no tool returns pictures to you, so do not retry viewing it. To check an image, use \
             bash: `file {path}` shows its type and pixel size, or use Python with PIL \
             (`Image.open(path).size`)."
        ));
    }
    if raw.contains(&0) {
        return ToolOutput::error(format!(
            "{path} is a binary file and cannot be viewed with this tool; use bash (e.g. `file`, \
             `xxd`) instead"
        ));
    }
    let text = String::from_utf8_lossy(raw);
    let lines = logical_lines(&text);
    let (start, end) = match range {
        None => (1, lines.len()),
        Some((start, end)) => {
            if start > lines.len().max(1) {
                return ToolOutput::error(format!(
                    "invalid `view_range`: start line {start} is beyond the end of {path}, which \
                     has {} lines",
                    lines.len()
                ));
            }
            (start, end.unwrap_or(lines.len()).min(lines.len()))
        }
    };
    if lines.is_empty() {
        return ToolOutput::ok(format!("{path} is empty"));
    }
    let mut s = format!("Here's the content of {path} with line numbers:\n");
    s.push_str(&number_lines(&lines[start - 1..end], start));
    if truncated {
        s.push_str(&format!(
            "\n[file truncated: only the first {} MiB were read]",
            MAX_FILE_BYTES / (1024 * 1024)
        ));
    }
    ToolOutput::ok(s)
}

async fn create(ctx: &ToolContext<'_>, path: &str, text: &str) -> Result<ToolOutput, ToolFatal> {
    Ok(match write_text(ctx, path, text, "create").await? {
        Ok(true) => ToolOutput::ok(format!("File overwritten: {path}")),
        Ok(false) => ToolOutput::ok(format!("File created: {path}")),
        Err(e) => e,
    })
}

async fn str_replace(
    ctx: &ToolContext<'_>,
    path: &str,
    old: &str,
    new: &str,
) -> Result<ToolOutput, ToolFatal> {
    let text = match read_text(ctx, path).await? {
        Ok(t) => t,
        Err(e) => return Ok(e),
    };
    let starts: Vec<usize> = text.match_indices(old).map(|(i, _)| i).collect();
    match starts.len() {
        0 => {
            return Ok(ToolOutput::error(format!(
                "No replacement was performed: old_str did not appear verbatim in {path}."
            )));
        }
        1 => {}
        n => {
            let lines: Vec<String> = starts
                .iter()
                .map(|i| (text[..*i].matches('\n').count() + 1).to_string())
                .collect();
            return Ok(ToolOutput::error(format!(
                "No replacement was performed: old_str occurs {n} times in {path} (lines {}); it \
                 must occur exactly once. Include more surrounding context to make it unique.",
                lines.join(", ")
            )));
        }
    }
    let at = starts[0];
    let updated = format!("{}{}{}", &text[..at], new, &text[at + old.len()..]);
    if let Err(e) = write_text(ctx, path, &updated, "edit").await? {
        return Ok(e);
    }
    let first_line = text[..at].matches('\n').count() + 1;
    let changed = new.matches('\n').count() + 1;
    Ok(ToolOutput::ok(edited_message(
        path, &updated, first_line, changed,
    )))
}

async fn insert(
    ctx: &ToolContext<'_>,
    path: &str,
    line: usize,
    insert_text: &str,
) -> Result<ToolOutput, ToolFatal> {
    let text = match read_text(ctx, path).await? {
        Ok(t) => t,
        Err(e) => return Ok(e),
    };
    let updated = match insert_lines(&text, line, insert_text) {
        Ok(u) => u,
        Err(n) => {
            return Ok(ToolOutput::error(format!(
                "invalid `insert_line` {line}: {path} has {n} lines, so it must be between 0 and \
                 {n}"
            )));
        }
    };
    if let Err(e) = write_text(ctx, path, &updated, "edit").await? {
        return Ok(e);
    }
    let inserted = logical_lines(insert_text).len().max(1);
    Ok(ToolOutput::ok(edited_message(
        path,
        &updated,
        line + 1,
        inserted,
    )))
}

// ---------------------------------------------------------------------------
// Text helpers
// ---------------------------------------------------------------------------

/// Lines of `text` as shown to the model: a trailing newline does not start
/// another line, and an empty text has no lines.
fn logical_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    text.strip_suffix('\n')
        .unwrap_or(text)
        .split('\n')
        .collect()
}

fn number_lines(lines: &[&str], first: usize) -> String {
    let mut s = String::new();
    for (i, line) in lines.iter().enumerate() {
        s.push_str(&format!("{:>6}\t{line}\n", first + i));
    }
    s
}

/// Insert `insert_text` after line `after` (0 = at the beginning). Returns
/// the number of lines on an out-of-range `after`.
fn insert_lines(text: &str, after: usize, insert_text: &str) -> Result<String, usize> {
    let lines = logical_lines(text);
    if after > lines.len() {
        return Err(lines.len());
    }
    let new_lines = insert_text.strip_suffix('\n').unwrap_or(insert_text);
    let mut out: Vec<&str> = Vec::with_capacity(lines.len() + 1);
    out.extend_from_slice(&lines[..after]);
    out.push(new_lines);
    out.extend_from_slice(&lines[after..]);
    let mut joined = out.join("\n");
    if text.is_empty() || text.ends_with('\n') {
        joined.push('\n');
    }
    Ok(joined)
}

/// "edited" message with a numbered snippet around lines
/// `first .. first + count` of the updated file.
fn edited_message(path: &str, updated: &str, first: usize, count: usize) -> String {
    let lines = logical_lines(updated);
    let start = first.saturating_sub(SNIPPET_CONTEXT).max(1);
    let end = (first + count - 1 + SNIPPET_CONTEXT).min(lines.len());
    let snippet = if start <= end {
        number_lines(&lines[start - 1..end], start)
    } else {
        String::new()
    };
    format!(
        "The file {path} has been edited. Here's a snippet of the result:\n{snippet}Review the \
         changes and make sure they are as expected."
    )
}

#[cfg(test)]
mod tests {
    use agents_core::sandbox::{SandboxError, Termination};
    use agents_core::testing_tool_sandbox::output;
    use agents_core::workspace_file::{EXIT_NOT_FOUND, EXIT_OUTSIDE};

    use super::*;
    use crate::tools::TRUNCATION_NOTE;
    use crate::tools::test_support::Fixture;

    async fn call(f: &Fixture, input: Value) -> ToolOutput {
        f.call(&TextEditorTool, input).await
    }

    #[test]
    fn definition_is_exact() {
        assert_eq!(
            TextEditorTool.definition(),
            json!({"type": "text_editor_20250728", "name": "str_replace_based_edit_tool"})
        );
        assert!(TextEditorTool.uses_sandbox());
        assert_eq!(
            TextEditorTool.category(),
            agents_core::tool::ToolCategory::Files
        );
    }

    #[test]
    fn lexical_path_check() {
        assert!(check_path("/workspace").is_ok());
        assert!(check_path("/workspace/a/b.txt").is_ok());
        assert!(check_path("/workspace/a/../b").is_ok());
        assert!(check_path("/workspace/./x").is_ok());
        assert!(check_path("workspace/a").unwrap_err().contains("absolute"));
        assert!(check_path("a.txt").unwrap_err().contains("absolute"));
        assert!(
            check_path("/workspace/../etc/passwd")
                .unwrap_err()
                .contains("outside")
        );
        assert!(check_path("/workspacex/a").unwrap_err().contains("outside"));
        assert!(check_path("/etc/passwd").unwrap_err().contains("outside"));
        assert!(check_path("/workspace/a\nb").is_err());
    }

    #[tokio::test]
    async fn invalid_parameters_are_fed_back_without_starting_sandbox() {
        let f = Fixture::new();
        let cases = [
            (json!("view"), "expected an object"),
            (json!({"path": "/workspace"}), "`command`"),
            (
                json!({"command": "rm", "path": "/workspace/a"}),
                "unknown command",
            ),
            (json!({"command": "view"}), "`path`"),
            (
                json!({"command": "view", "path": 1}),
                "`path` must be a string",
            ),
            (json!({"command": "view", "path": "a.txt"}), "absolute"),
            (
                json!({"command": "view", "path": "/workspace/../etc"}),
                "outside",
            ),
            (
                json!({"command": "view", "path": "/workspace/a", "view_range": [0, 3]}),
                "view_range",
            ),
            (
                json!({"command": "view", "path": "/workspace/a", "view_range": [5, 3]}),
                "before start",
            ),
            (
                json!({"command": "view", "path": "/workspace/a", "view_range": [1]}),
                "view_range",
            ),
            (
                json!({"command": "create", "path": "/workspace/a"}),
                "`file_text`",
            ),
            (
                json!({"command": "str_replace", "path": "/workspace/a"}),
                "`old_str`",
            ),
            (
                json!({"command": "str_replace", "path": "/workspace/a", "old_str": ""}),
                "empty",
            ),
            (
                json!({"command": "str_replace", "path": "/workspace/a", "old_str": "x", "new_str": 1}),
                "`new_str`",
            ),
            (
                json!({"command": "insert", "path": "/workspace/a", "insert_text": "x"}),
                "`insert_line`",
            ),
            (
                json!({"command": "insert", "path": "/workspace/a", "insert_line": -1, "insert_text": "x"}),
                "non-negative",
            ),
            (
                json!({"command": "insert", "path": "/workspace/a", "insert_line": 0}),
                "`insert_text`",
            ),
            (
                json!({"command": "undo_edit", "path": "/workspace/a"}),
                "not supported",
            ),
        ];
        for (input, needle) in cases {
            let out = call(&f, input.clone()).await;
            assert!(out.is_error, "{input}");
            assert!(out.content.contains(needle), "{input}: {}", out.content);
        }
        assert!(!f.lazy.started());
    }

    #[tokio::test]
    async fn path_and_content_never_interpolated() {
        let f = Fixture::new();
        f.fake.push_output(0, "0");
        let path = "/workspace/$(touch pwned) 'x\".txt";
        let text = "$(rm -rf /) `id`";
        let out = call(
            &f,
            json!({"command": "create", "path": path, "file_text": text}),
        )
        .await;
        assert_eq!(out, ToolOutput::ok(format!("File created: {path}")));
        let exec = &f.fake.execs()[0].request;
        assert_eq!(exec.argv[0..2], ["sh", "-c"]);
        assert!(!exec.argv[2].contains("pwned") && !exec.argv[2].contains("rm -rf"));
        assert_eq!(exec.argv[3..], ["sh", path, "create"]);
        assert_eq!(exec.stdin.as_deref(), Some(text.as_bytes()));
    }

    #[tokio::test]
    async fn view_file_numbers_lines_and_ranges() {
        let f = Fixture::new();
        f.fake.push_output(0, "file\na\nb\nc\n");
        let out = call(&f, json!({"command": "view", "path": "/workspace/f"})).await;
        assert!(!out.is_error);
        assert!(
            out.content.contains("     1\ta\n     2\tb\n     3\tc\n"),
            "{}",
            out.content
        );

        f.fake.push_output(0, "file\na\nb\nc\n");
        let out = call(
            &f,
            json!({"command": "view", "path": "/workspace/f", "view_range": [2, -1]}),
        )
        .await;
        assert!(
            out.content.ends_with("     2\tb\n     3\tc\n"),
            "{}",
            out.content
        );
        assert!(!out.content.contains("\ta\n"));

        f.fake.push_output(0, "file\na\nb\nc\n");
        let out = call(
            &f,
            json!({"command": "view", "path": "/workspace/f", "view_range": [9, 10]}),
        )
        .await;
        assert!(out.is_error);
        assert!(out.content.contains("3 lines"));
    }

    #[tokio::test]
    async fn view_directory_lists_sorted_entries() {
        let f = Fixture::new();
        f.fake.push_output(
            0,
            "dir\nf /workspace/b.txt\nd /workspace/a\nf /workspace/a/x\n",
        );
        let out = call(&f, json!({"command": "view", "path": "/workspace"})).await;
        assert!(!out.is_error);
        assert!(
            out.content
                .ends_with("/workspace/a/\n/workspace/a/x\n/workspace/b.txt\n"),
            "{}",
            out.content
        );
    }

    #[tokio::test]
    async fn script_exit_codes_become_errors() {
        let f = Fixture::new();
        f.fake
            .push_exec(Ok(output(EXIT_OUTSIDE, b"", b"/etc/passwd")));
        let out = call(&f, json!({"command": "view", "path": "/workspace/link"})).await;
        assert!(out.is_error);
        assert!(
            out.content.contains("outside /workspace"),
            "{}",
            out.content
        );
        assert!(out.content.contains("/etc/passwd"));

        f.fake.push_exec(Ok(output(EXIT_NOT_FOUND, b"", b"")));
        let out = call(&f, json!({"command": "view", "path": "/workspace/nope"})).await;
        assert!(out.is_error);
        assert!(out.content.contains("does not exist"));

        let mut timed_out = output(0, b"", b"");
        timed_out.termination = Termination::TimedOut;
        f.fake.push_exec(Ok(timed_out));
        let out = call(&f, json!({"command": "view", "path": "/workspace/x"})).await;
        assert!(out.is_error);
        assert!(out.content.contains("timed out"));

        f.fake.push_exec(Err(SandboxError::Other("gone".into())));
        let out = call(&f, json!({"command": "view", "path": "/workspace/x"})).await;
        assert!(out.is_error);
        assert!(out.content.contains("gone"));
    }

    #[tokio::test]
    async fn str_replace_requires_exactly_one_occurrence() {
        let f = Fixture::new();
        f.fake.push_output(0, "foo\nbar\nfoo\n");
        let out = call(
            &f,
            json!({"command": "str_replace", "path": "/workspace/f", "old_str": "foo", "new_str": "x"}),
        )
        .await;
        assert!(out.is_error);
        assert!(out.content.contains("occurs 2 times"), "{}", out.content);
        assert!(out.content.contains("lines 1, 3"));
        assert_eq!(f.fake.execs().len(), 1, "nothing written");

        f.fake.push_output(0, "foo\n");
        let out = call(
            &f,
            json!({"command": "str_replace", "path": "/workspace/f", "old_str": "zzz", "new_str": "x"}),
        )
        .await;
        assert!(out.is_error);
        assert!(out.content.contains("did not appear"));
    }

    #[tokio::test]
    async fn str_replace_writes_updated_content() {
        let f = Fixture::new();
        f.fake.push_output(0, "one\ntwo\nthree\n");
        f.fake.push_output(0, "1");
        let out = call(
            &f,
            json!({"command": "str_replace", "path": "/workspace/f", "old_str": "two", "new_str": "2"}),
        )
        .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("     2\t2\n"), "{}", out.content);
        let execs = f.fake.execs();
        assert_eq!(
            execs[1].request.stdin.as_deref(),
            Some(&b"one\n2\nthree\n"[..])
        );
        assert_eq!(execs[1].request.argv.last().unwrap(), "edit");
    }

    /// sandbox-preinstalled-tools D7: images get an error that says the
    /// model cannot see them and how to check them instead; the format comes
    /// from the leading bytes, not the file name.
    #[tokio::test]
    async fn viewing_an_image_explains_it_cannot_be_seen() {
        let cases: [(&str, &[u8], &str); 4] = [
            (
                "/workspace/radar.png",
                b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR",
                "PNG",
            ),
            (
                "/workspace/photo.dat",
                b"\xff\xd8\xff\xe0\x00\x10JFIF\x00",
                "JPEG",
            ),
            ("/workspace/a.gif", b"GIF89a\x01\x00\x01\x00", "GIF"),
            ("/workspace/b.webp", b"RIFF\x24\x00\x00\x00WEBPVP8 ", "WebP"),
        ];
        for (path, bytes, kind) in cases {
            let f = Fixture::new();
            let mut stdout = b"file\n".to_vec();
            stdout.extend_from_slice(bytes);
            f.fake.push_exec(Ok(output(0, &stdout, b"")));
            let out = call(&f, json!({"command": "view", "path": path})).await;
            assert!(out.is_error, "{path}");
            assert!(
                out.content
                    .starts_with(&format!("{path} is a {kind} image.")),
                "{}",
                out.content
            );
            assert!(
                out.content.contains("You cannot see images"),
                "{}",
                out.content
            );
            assert!(out.content.contains("do not retry"), "{}", out.content);
            assert!(
                out.content.contains(&format!("`file {path}`")),
                "{}",
                out.content
            );
            assert!(out.content.contains("PIL"), "{}", out.content);
        }
    }

    #[tokio::test]
    async fn binary_and_large_files_rejected() {
        let f = Fixture::new();
        f.fake.push_exec(Ok(output(0, b"file\n\x00\x01", b"")));
        let out = call(&f, json!({"command": "view", "path": "/workspace/b"})).await;
        assert!(out.is_error);
        assert!(out.content.contains("binary"));

        let mut big = output(0, b"x", b"");
        big.truncated = true;
        f.fake.push_exec(Ok(big));
        let out = call(
            &f,
            json!({"command": "str_replace", "path": "/workspace/b", "old_str": "x"}),
        )
        .await;
        assert!(out.is_error);
        assert!(out.content.contains("larger than"));
    }

    #[tokio::test]
    async fn result_is_capped() {
        let f = Fixture::with_max_bytes(100);
        f.fake
            .push_output(0, &format!("file\n{}", "line\n".repeat(100)));
        let out = call(&f, json!({"command": "view", "path": "/workspace/f"})).await;
        assert!(out.content.len() <= 100);
        assert!(out.content.ends_with(TRUNCATION_NOTE));
    }

    #[test]
    fn insert_lines_positions() {
        assert_eq!(insert_lines("a\nb\n", 0, "x").unwrap(), "x\na\nb\n");
        assert_eq!(insert_lines("a\nb\n", 1, "x\n").unwrap(), "a\nx\nb\n");
        assert_eq!(insert_lines("a\nb\n", 2, "x\ny").unwrap(), "a\nb\nx\ny\n");
        assert_eq!(insert_lines("a\nb", 2, "x").unwrap(), "a\nb\nx");
        assert_eq!(insert_lines("", 0, "x").unwrap(), "x\n");
        assert_eq!(insert_lines("a\n", 2, "x"), Err(1));
    }

    #[test]
    fn logical_lines_counts() {
        assert!(logical_lines("").is_empty());
        assert_eq!(logical_lines("a"), ["a"]);
        assert_eq!(logical_lines("a\n"), ["a"]);
        assert_eq!(logical_lines("a\n\n"), ["a", ""]);
    }
}
