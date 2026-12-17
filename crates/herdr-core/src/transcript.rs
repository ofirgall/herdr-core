//! Reading a full-screen agent's history from its transcript instead of
//! scrolling it: a terminal labelled `claude.transcript` (a Claude Code
//! session's JSONL file) has its history read from the end of that file, so
//! the program is never scrolled and its input never waits.

use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

/// The label naming the transcript.
pub const LABEL: &str = "claude.transcript";
/// Bytes read per step, from the end of the file backwards.
const CHUNK: u64 = 256 * 1024;
const INDENT: &str = "  ";
const RESULT: &str = "  ⎿  ";

/// The transcript a terminal's labels name: an absolute path, else none.
pub fn path(labels: &BTreeMap<String, String>) -> Option<PathBuf> {
    labels.get(LABEL).map(PathBuf::from).filter(|p| p.is_absolute())
}

#[derive(Deserialize)]
struct Entry {
    #[serde(rename = "type")]
    kind: String,
    message: Option<Message>,
    #[serde(default, rename = "isMeta")]
    meta: bool,
    #[serde(default, rename = "isSidechain")]
    sidechain: bool,
    #[serde(default, rename = "isCompactSummary")]
    summary: bool,
}

#[derive(Deserialize)]
struct Message {
    content: Content,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Content {
    Text(String),
    Blocks(Vec<Block>),
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Block {
    Text {
        text: String,
    },
    ToolUse {
        name: String,
        #[serde(default)]
        input: Value,
    },
    ToolResult {
        #[serde(default)]
        content: Value,
    },
    #[serde(other)]
    Other,
}

/// One transcript line as rows at most `cols` wide: a prompt (`> `), the
/// agent's text (`⏺ `), a tool call (`⏺ Name(arg)`, one row) and its result
/// (`  ⎿  ` and its first line, then how many more). Each but a result starts
/// with a blank row. Thinking, pictures, meta and side-chain entries, and
/// anything else are left out.
pub fn rows(line: &str, cols: usize) -> Vec<String> {
    let Ok(entry) = serde_json::from_str::<Entry>(line) else { return Vec::new() };
    let Some(message) = entry.message.filter(|_| !(entry.meta || entry.sidechain || entry.summary)) else {
        return Vec::new();
    };
    let user = match entry.kind.as_str() {
        "user" => true,
        "assistant" => false,
        _ => return Vec::new(),
    };
    let blocks = match message.content {
        Content::Text(text) => vec![Block::Text { text }],
        Content::Blocks(blocks) => blocks,
    };
    let cols = cols.max(8);
    let mut out = Vec::new();
    for block in blocks {
        match block {
            // Wrapped commands and reminders, not something a person typed.
            Block::Text { text } if user && text.trim_start().starts_with('<') => {}
            Block::Text { text } if !text.trim().is_empty() => {
                out.push(String::new());
                out.extend(wrap(text.trim(), if user { "> " } else { "⏺ " }, cols));
            }
            Block::ToolUse { name, input } => {
                out.push(String::new());
                let arg = argument(&input).map(|a| format!("({a})")).unwrap_or_default();
                out.push(clip(&format!("⏺ {name}{arg}"), cols));
            }
            Block::ToolResult { content } => {
                let text = result_text(&content);
                let mut lines = text.lines().map(str::trim_end).filter(|l| !l.trim().is_empty());
                let Some(first) = lines.next() else { continue };
                out.push(clip(&format!("{RESULT}{}", clean(first)), cols));
                let more = lines.count();
                if more > 0 {
                    out.push(format!("     … +{more} lines"));
                }
            }
            _ => {}
        }
    }
    out
}

/// What a tool call is about, on one line: the first of the usual arguments.
fn argument(input: &Value) -> Option<String> {
    const KEYS: [&str; 9] =
        ["command", "file_path", "path", "pattern", "url", "query", "description", "skill", "prompt"];
    let map = input.as_object()?;
    let value = KEYS.iter().find_map(|k| map.get(*k)?.as_str()).or_else(|| map.values().find_map(Value::as_str))?;
    Some(value.split_whitespace().collect::<Vec<_>>().join(" "))
}

fn result_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => {
            blocks.iter().filter_map(|b| b.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n")
        }
        _ => String::new(),
    }
}

/// No control characters, tabs as spaces.
fn clean(line: &str) -> String {
    line.replace('\t', "    ").chars().filter(|c| !c.is_control()).collect()
}

/// One row: cut at `cols` with an ellipsis.
fn clip(line: &str, cols: usize) -> String {
    let line = clean(line);
    if line.chars().count() <= cols {
        return line;
    }
    let mut cut: String = line.chars().take(cols - 1).collect();
    cut.push('…');
    cut
}

/// Text as rows: the first row after `first`, the rest indented, long lines
/// broken at the last space that fits (or mid-word when none does).
fn wrap(text: &str, first: &str, cols: usize) -> Vec<String> {
    let mut rows = Vec::new();
    for line in text.lines() {
        let mut rest: Vec<char> = clean(line.trim_end()).chars().collect();
        loop {
            let lead = if rows.is_empty() { first } else { INDENT };
            let room = cols - lead.chars().count();
            if rest.len() <= room {
                rows.push(format!("{lead}{}", rest.iter().collect::<String>()));
                break;
            }
            let at = rest[..=room].iter().rposition(|c| *c == ' ').filter(|&i| i > 0).unwrap_or(room);
            rows.push(format!("{lead}{}", rest[..at].iter().collect::<String>().trim_end()));
            rest.drain(..at);
            while rest.first() == Some(&' ') {
                rest.remove(0);
            }
        }
    }
    rows
}

/// What a read of one transcript gave: good while the file keeps its size and
/// time and the screen its width.
struct Cached {
    len: u64,
    modified: Option<SystemTime>,
    cols: usize,
    rows: Vec<String>,
    whole: bool,
}

/// Transcripts read lately; a few, so reading several agents in turn still hits.
static CACHE: Mutex<Vec<(PathBuf, Cached)>> = Mutex::new(Vec::new());
const CACHED: usize = 8;

/// [`tail`]'s rows, answered from the last read of the same file when nothing
/// was written to it since and that read covers this one. Always all there is:
/// `lines` rows, or every row when the transcript is shorter.
pub fn read(path: &Path, lines: usize, cols: usize) -> io::Result<Vec<String>> {
    let meta = std::fs::metadata(path)?;
    let (len, modified) = (meta.len(), meta.modified().ok());
    let cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let hit = cache.iter().find(|(p, c)| {
        p == path && c.len == len && c.modified == modified && c.cols == cols && (c.whole || c.rows.len() >= lines)
    });
    if let Some((_, c)) = hit {
        return Ok(c.rows[c.rows.len().saturating_sub(lines)..].to_vec());
    }
    drop(cache); // not held while reading
    let (rows, whole) = tail(path, lines, cols)?;
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.retain(|(p, _)| p != path);
    if cache.len() >= CACHED {
        cache.remove(0);
    }
    cache.push((path.to_path_buf(), Cached { len, modified, cols, rows: rows.clone(), whole }));
    Ok(rows)
}

/// The last `lines` rows of a transcript, read from its end: only as much of
/// the file as those rows need. True when the whole file was read (there is
/// nothing older). An unreadable file is an error; an unparsable line is skipped.
pub fn tail(path: &Path, lines: usize, cols: usize) -> io::Result<(Vec<String>, bool)> {
    let mut file = File::open(path)?;
    let mut end = file.metadata()?.len();
    // Newest first: rows of whole entries, then the start of a line not yet whole.
    let mut entries: Vec<Vec<String>> = Vec::new();
    let mut count = 0;
    let mut partial: Vec<u8> = Vec::new();
    let mut buf = Vec::new();
    while count < lines {
        if end == 0 {
            if !partial.is_empty() {
                let r = rows(&String::from_utf8_lossy(&partial), cols);
                count += r.len();
                entries.push(r);
            }
            break;
        }
        let start = end.saturating_sub(CHUNK);
        buf.resize((end - start) as usize, 0);
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut buf)?;
        end = start;
        buf.extend_from_slice(&partial);
        let mut pieces = buf.split(|b| *b == b'\n').rev().peekable();
        let mut last = Vec::new();
        while let Some(piece) = pieces.next() {
            if pieces.peek().is_none() {
                last = piece.to_vec(); // may start mid-line: wait for the chunk before
                break;
            }
            if !piece.is_empty() {
                let r = rows(&String::from_utf8_lossy(piece), cols);
                count += r.len();
                entries.push(r);
            }
        }
        partial = last;
        buf.clear();
    }
    let whole = count < lines;
    let mut all: Vec<String> = entries.into_iter().rev().flatten().collect();
    while all.first().is_some_and(String::is_empty) {
        all.remove(0);
    }
    let all = all.split_off(all.len().saturating_sub(lines));
    Ok((all, whole))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn line(v: Value) -> String {
        v.to_string()
    }

    fn user(text: &str) -> String {
        line(json!({"type": "user", "message": {"role": "user", "content": text}}))
    }

    fn assistant(blocks: Value) -> String {
        line(json!({"type": "assistant", "message": {"role": "assistant", "content": blocks}}))
    }

    #[test]
    fn prompts_text_tool_calls_and_results_become_rows() {
        let call = assistant(json!([
            {"type": "thinking", "thinking": "secret"},
            {"type": "text", "text": "Let me look."},
            {"type": "tool_use", "id": "1", "name": "Bash", "input": {"command": "ls\n-la", "description": "list"}}
        ]));
        let result = line(json!({"type": "user", "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "1", "content": "a.txt\n\nb.txt\nc.txt"}
        ]}}));
        let listed = line(
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "content": [{"type": "text", "text": "ok"}]}]}}),
        );
        let mut got = Vec::new();
        for l in [user("hi there"), call, result, listed] {
            got.extend(rows(&l, 40));
        }
        assert_eq!(
            got,
            ["", "> hi there", "", "⏺ Let me look.", "", "⏺ Bash(ls -la)", "  ⎿  a.txt", "     … +2 lines", "  ⎿  ok"]
        );
    }

    #[test]
    fn meta_side_chains_summaries_reminders_and_other_entries_are_left_out() {
        let skipped = [
            line(json!({"type": "user", "isMeta": true, "message": {"content": "skill text"}})),
            line(
                json!({"type": "assistant", "isSidechain": true, "message": {"content": [{"type": "text", "text": "x"}]}}),
            ),
            line(json!({"type": "user", "isCompactSummary": true, "message": {"content": "summary"}})),
            user("<system-reminder>x</system-reminder>"),
            line(json!({"type": "system", "subtype": "turn_duration", "content": "x"})),
            line(json!({"type": "user", "message": {"content": [{"type": "image", "source": {}}]}})),
            "not json".into(),
        ];
        for l in skipped {
            assert_eq!(rows(&l, 40), Vec::<String>::new(), "{l}");
        }
    }

    #[test]
    fn long_lines_wrap_at_spaces_and_long_calls_are_clipped() {
        let text =
            rows(&assistant(json!([{"type": "text", "text": "alpha beta gamma delta\nepsilonzetaetathetaiota"}])), 12);
        assert_eq!(text, ["", "⏺ alpha beta", "  gamma", "  delta", "  epsilonzet", "  aetathetai", "  ota"]);
        let call = rows(
            &assistant(json!([{"type": "tool_use", "name": "Read", "input": {"file_path": "/a/very/long/path"}}])),
            12,
        );
        assert_eq!(call, ["", "⏺ Read(/a/v…"]);
    }

    fn transcript(lines: &[String]) -> PathBuf {
        let p = crate::test_tmp().join(format!("hc-transcript-{}.jsonl", crate::platform::random_hex()));
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, lines.join("\n") + "\n").unwrap();
        p
    }

    #[test]
    fn the_tail_is_read_from_the_end_across_chunks() {
        // Entries far bigger than a chunk, so lines span chunk boundaries.
        let big = "x".repeat(CHUNK as usize);
        let mut lines = Vec::new();
        for i in 0..6 {
            lines.push(user(&format!("prompt {i}")));
            lines.push(line(json!({"type": "assistant", "padding": big, "message": {"content": [{"type": "text", "text": format!("answer {i}")}]}})));
        }
        let p = transcript(&lines);
        let (rows, whole) = tail(&p, 3, 40).unwrap();
        assert_eq!((rows, whole), (vec!["> prompt 5".into(), String::new(), "⏺ answer 5".into()], false));
        let (rows, whole) = tail(&p, 1000, 40).unwrap();
        assert!(whole);
        assert_eq!(rows.first().map(String::as_str), Some("> prompt 0"));
        assert_eq!(rows.iter().filter(|r| r.starts_with('⏺')).count(), 6);
        std::fs::remove_file(&p).unwrap();
        assert!(tail(&p, 10, 40).is_err(), "unreadable");
    }

    #[test]
    fn a_read_is_reused_until_the_transcript_changes() {
        let p = transcript(&[user("one"), user("two")]);
        assert_eq!(read(&p, 10, 40).unwrap(), ["> one", "", "> two"]);
        assert_eq!(read(&p, 1, 40).unwrap(), ["> two"], "a shorter read from the same rows");
        // Written to since: read again, whatever the clock says.
        std::fs::write(&p, [user("one"), user("two"), user("three")].join("\n")).unwrap();
        assert_eq!(read(&p, 1, 40).unwrap(), ["> three"]);
        std::fs::remove_file(&p).unwrap();
        assert!(read(&p, 1, 40).is_err(), "gone: not answered from memory");
    }

    #[test]
    fn only_an_absolute_transcript_label_counts() {
        let labels = |v: &str| BTreeMap::from([(LABEL.to_string(), v.to_string())]);
        let abs = std::env::temp_dir().join("s.jsonl");
        assert_eq!(path(&labels(abs.to_str().unwrap())), Some(abs));
        assert_eq!(path(&labels("s.jsonl")), None);
        assert_eq!(path(&BTreeMap::new()), None);
    }
}
