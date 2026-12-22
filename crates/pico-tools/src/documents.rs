//! Document text extraction and the `document_read` tool (Addendum v16).
//!
//! [`extract_bytes`] classifies and extracts text from a document without any
//! external parser dependencies:
//!
//! * Binary sniffing: a NUL byte or more than 30% non-printable bytes is
//!   refused with `"binary document unsupported"`.
//! * Bytes are decoded as UTF-8 with lossy replacement.
//! * HTML is reduced to text by removing comments, `script`/`style` blocks and
//!   tags (tags become spaces), decoding common entities and collapsing runs of
//!   whitespace.
//! * JSON is validated and pretty-printed; invalid JSON is passed through.
//! * CSV/TSV, Markdown, logs and plain text are passed through unchanged.
//! * Extracted text is capped to `max_bytes` on a UTF-8 character boundary and
//!   the `truncated` flag records whether anything was cut.
//!
//! [`DocumentTool`] exposes `document_read` with `{"path": "relative"}`. Path
//! resolution and file opening reuse [`crate::workspace::Workspace`], so the
//! same secret-name, device, absolute/`..` escape, symlink and special-file
//! denials apply as for `read_file`.

use std::fmt;
use std::path::Path;

use pico_agent::{ToolExecutor, ToolOutcome, ToolSpec};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::schema::{MAX_ARGS_BYTES, MAX_PATH_BYTES};
use crate::workspace::{PathError, Workspace, WorkspaceLimits, DEFAULT_MAX_FILE_BYTES};

/// Default maximum extracted text bytes when no other cap is configured.
pub const DEFAULT_DOCUMENT_MAX_BYTES: usize = 64 * 1024;
/// Error message for refused binary input.
pub const BINARY_DOCUMENT_ERROR: &str = "binary document unsupported";

/// Detected document format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DocFormat {
    Text,
    Markdown,
    Json,
    Csv,
    Html,
    Log,
    Pdf,
    Docx,
    Xlsx,
}

impl DocFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            DocFormat::Text => "text",
            DocFormat::Markdown => "markdown",
            DocFormat::Json => "json",
            DocFormat::Csv => "csv",
            DocFormat::Html => "html",
            DocFormat::Log => "log",
            DocFormat::Pdf => "pdf",
            DocFormat::Docx => "docx",
            DocFormat::Xlsx => "xlsx",
        }
    }
}

impl fmt::Display for DocFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Result of extracting text from a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedDoc {
    pub format: DocFormat,
    pub text: String,
    pub truncated: bool,
    /// Number of source bytes read from the input slice.
    pub bytes_read: usize,
}

/// Extract text from `data`.
///
/// `hint` is typically a file name, extension or MIME type used to pick the
/// format; `None` falls back to content sniffing. `max_bytes` caps the
/// extracted text (0 selects [`DEFAULT_DOCUMENT_MAX_BYTES`]).
pub fn extract_bytes(
    data: &[u8],
    hint: Option<&str>,
    max_bytes: usize,
) -> Result<ExtractedDoc, String> {
    let cap = if max_bytes == 0 {
        DEFAULT_DOCUMENT_MAX_BYTES
    } else {
        max_bytes
    };
    if let Some(format) = sniff_office_format(data, hint)? {
        let raw = match format {
            DocFormat::Pdf => crate::office::extract_pdf(data)?,
            DocFormat::Docx => crate::office::extract_docx(data)?,
            DocFormat::Xlsx => crate::office::extract_xlsx(data)?,
            _ => unreachable!("office sniff only returns PDF/DOCX/XLSX"),
        };
        let (text, truncated) = cap_text(raw, cap);
        return Ok(ExtractedDoc {
            format,
            text,
            truncated,
            bytes_read: data.len(),
        });
    }
    if is_binary(data) {
        return Err(BINARY_DOCUMENT_ERROR.to_string());
    }
    let raw = String::from_utf8_lossy(data).into_owned();
    let format = classify_format(hint, &raw);
    let text = match format {
        DocFormat::Html => html_to_text(&raw),
        DocFormat::Json => match serde_json::from_str::<Value>(&raw) {
            Ok(value) => serde_json::to_string_pretty(&value).unwrap_or(raw),
            Err(_) => raw,
        },
        DocFormat::Text
        | DocFormat::Markdown
        | DocFormat::Csv
        | DocFormat::Log
        | DocFormat::Pdf
        | DocFormat::Docx
        | DocFormat::Xlsx => raw,
    };
    let (text, truncated) = cap_text(text, cap);
    Ok(ExtractedDoc {
        format,
        text,
        truncated,
        bytes_read: data.len(),
    })
}

/// Sniff PDF (`%PDF-`) and zip (`PK\x03\x04`) magic bytes. For zip archives
/// the `hint` extension picks DOCX vs XLSX; anything else is refused with a
/// clear error rather than decoded as text.
fn sniff_office_format(data: &[u8], hint: Option<&str>) -> Result<Option<DocFormat>, String> {
    if data.starts_with(b"%PDF-") {
        return Ok(Some(DocFormat::Pdf));
    }
    if data.starts_with(b"PK\x03\x04") || data.starts_with(b"PK\x05\x06") {
        let ext = hint
            .and_then(|hint| {
                let lower = hint.trim().to_ascii_lowercase();
                let mime = lower.split(';').next().unwrap_or(&lower).trim();
                match mime {
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => {
                        return Some("docx".to_string());
                    }
                    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => {
                        return Some("xlsx".to_string());
                    }
                    _ => {}
                }
                let base = mime.rsplit(['/', '\\']).next().unwrap_or(mime);
                base.rsplit_once('.').map(|(_, ext)| ext.to_string())
            })
            .unwrap_or_default();
        return match ext.as_str() {
            "docx" => Ok(Some(DocFormat::Docx)),
            "xlsx" => Ok(Some(DocFormat::Xlsx)),
            _ => Err(
                "unsupported zip document (expected .docx or .xlsx; provide a file name hint)"
                    .to_string(),
            ),
        };
    }
    Ok(None)
}

fn is_binary(data: &[u8]) -> bool {
    if data.is_empty() {
        return false;
    }
    if data.contains(&0) {
        return true;
    }
    let mut non_printable = 0usize;
    for &byte in data {
        let printable = matches!(byte, b'\t' | b'\n' | b'\r' | 0x0c | 0x20..=0x7e) || byte >= 0x80;
        if !printable {
            non_printable += 1;
        }
    }
    // Strictly more than 30% non-printable bytes is treated as binary.
    non_printable * 100 > data.len() * 30
}

fn classify_format(hint: Option<&str>, text: &str) -> DocFormat {
    let Some(hint) = hint else {
        return sniff_format(text);
    };
    let lower = hint.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return sniff_format(text);
    }
    let mime = lower.split(';').next().unwrap_or(&lower).trim();
    match mime {
        "application/json" | "text/json" => return DocFormat::Json,
        "text/html" | "application/xhtml+xml" => return DocFormat::Html,
        "text/csv" | "text/tab-separated-values" => return DocFormat::Csv,
        "text/markdown" => return DocFormat::Markdown,
        "text/plain" => return DocFormat::Text,
        _ => {}
    }
    let base = mime.rsplit(['/', '\\']).next().unwrap_or(mime);
    let extension = base.rsplit_once('.').map(|(_, ext)| ext).unwrap_or(base);
    match extension {
        "json" => DocFormat::Json,
        "html" | "htm" | "xhtml" => DocFormat::Html,
        "md" | "markdown" | "mdx" => DocFormat::Markdown,
        "csv" | "tsv" => DocFormat::Csv,
        "log" => DocFormat::Log,
        "txt" | "text" => DocFormat::Text,
        _ => sniff_format(text),
    }
}

fn sniff_format(text: &str) -> DocFormat {
    let trimmed = text.trim_start();
    if trimmed.is_empty() {
        return DocFormat::Text;
    }
    let prefix: String = trimmed.chars().take(64).collect();
    let lower = prefix.to_ascii_lowercase();
    if lower.starts_with("<!doctype html")
        || lower.starts_with("<html")
        || lower.starts_with("<head")
        || lower.starts_with("<body")
        || lower.starts_with("<div")
        || lower.starts_with("<p>")
    {
        return DocFormat::Html;
    }
    if (trimmed.starts_with('{') || trimmed.starts_with('['))
        && serde_json::from_str::<Value>(trimmed).is_ok()
    {
        return DocFormat::Json;
    }
    let first_line = text.lines().next().unwrap_or("");
    if first_line.contains('\t') && first_line.split('\t').count() >= 2 {
        return DocFormat::Csv;
    }
    DocFormat::Text
}

fn cap_text(text: String, max: usize) -> (String, bool) {
    if text.len() <= max {
        return (text, false);
    }
    let mut cut = max;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut out = text;
    out.truncate(cut);
    (out, true)
}

/// Strip comments, `script`/`style` elements and tags from HTML, replacing
/// tags with spaces so adjacent text does not run together.
fn html_to_text(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len() / 2);
    let mut i = 0usize;
    while i < input.len() {
        if lower[i..].starts_with("<!--") {
            match lower[i + 4..].find("-->") {
                Some(pos) => i = i + 4 + pos + 3,
                None => break,
            }
        } else if opens_tag(&lower[i..], "script") || opens_tag(&lower[i..], "style") {
            let tag = if opens_tag(&lower[i..], "script") {
                "script"
            } else {
                "style"
            };
            let close_pattern = format!("</{tag}");
            let Some(open_end) = lower[i..].find('>').map(|p| i + p + 1) else {
                break;
            };
            match lower[open_end..].find(&close_pattern) {
                Some(pos) => {
                    let close_start = open_end + pos;
                    match lower[close_start..].find('>') {
                        Some(end) => i = close_start + end + 1,
                        None => break,
                    }
                }
                None => break,
            }
        } else if bytes[i] == b'<' {
            let mut j = i + 1;
            let mut quote: Option<u8> = None;
            while j < bytes.len() {
                let byte = bytes[j];
                match quote {
                    Some(q) if byte == q => quote = None,
                    Some(_) => {}
                    None if byte == b'"' || byte == b'\'' => quote = Some(byte),
                    None if byte == b'>' => break,
                    None => {}
                }
                j += 1;
            }
            if j < bytes.len() {
                i = j + 1;
            } else {
                break;
            }
            out.push(' ');
        } else {
            let ch = input[i..].chars().next().unwrap_or('\u{fffd}');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    let decoded = decode_entities(&out);
    collapse_whitespace(&decoded)
}

/// Whether `slice` starts with `<tag` followed by a tag boundary.
fn opens_tag(slice: &str, tag: &str) -> bool {
    let Some(rest) = slice.strip_prefix('<') else {
        return false;
    };
    let Some(after) = rest.strip_prefix(tag) else {
        return false;
    };
    match after.as_bytes().first() {
        None => true,
        Some(b) => matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b'/' | b'>'),
    }
}

fn decode_entities(input: &str) -> String {
    input
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
}

fn collapse_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut pending_space = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out
}

/// Configuration for [`DocumentTool`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentConfig {
    /// Disabled by default, matching the other optional tools.
    pub enabled: bool,
    /// Maximum extracted text bytes returned (default 64 KiB).
    pub max_bytes: usize,
}

impl Default for DocumentConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_bytes: DEFAULT_DOCUMENT_MAX_BYTES,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DocumentReadArgs {
    path: String,
}

fn document_read_parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": {
                "type": "string",
                "description": "Workspace-relative path of the document to read"
            }
        },
        "required": ["path"],
        "additionalProperties": false
    })
}

/// `ToolExecutor` exposing `document_read`.
pub struct DocumentTool {
    workspace: Option<Workspace>,
    config: DocumentConfig,
}

impl DocumentTool {
    /// Create a tool confined to `workspace_root`. The root is canonicalized
    /// by [`Workspace`]; path denials reuse the same policy as `read_file`.
    pub fn new(workspace_root: impl AsRef<Path>, config: DocumentConfig) -> Self {
        Self::from_workspace_result(
            Workspace::with_limits(workspace_root, workspace_limits()),
            config,
        )
    }

    /// Create a tool from an already-configured workspace.
    pub fn from_workspace(workspace: Workspace, config: DocumentConfig) -> Self {
        Self {
            workspace: Some(workspace),
            config,
        }
    }

    fn from_workspace_result(
        workspace: Result<Workspace, PathError>,
        config: DocumentConfig,
    ) -> Self {
        Self {
            workspace: workspace.ok(),
            config,
        }
    }

    pub fn config(&self) -> &DocumentConfig {
        &self.config
    }
}

fn workspace_limits() -> WorkspaceLimits {
    WorkspaceLimits {
        max_read_bytes: DEFAULT_MAX_FILE_BYTES as usize,
        ..WorkspaceLimits::default()
    }
}

impl ToolExecutor for DocumentTool {
    fn specs(&self) -> Vec<ToolSpec> {
        vec![ToolSpec::new(
            "document_read",
            "Read a workspace document and return extracted text with its detected format, bounded to the configured limit.",
            document_read_parameters(),
        )]
    }

    fn execute(&mut self, name: &str, arguments_json: &str) -> ToolOutcome {
        if name != "document_read" {
            return ToolOutcome::Denied(format!("tool `{name}` is not available"));
        }
        if !self.config.enabled {
            return ToolOutcome::Denied("document tool is disabled".to_string());
        }
        if arguments_json.len() > MAX_ARGS_BYTES {
            return ToolOutcome::Err(format!(
                "serialized arguments are {} bytes, limit is {}",
                arguments_json.len(),
                MAX_ARGS_BYTES
            ));
        }
        let args: DocumentReadArgs = match serde_json::from_str(arguments_json) {
            Ok(args) => args,
            Err(err) => {
                return ToolOutcome::Err(format!("invalid document_read arguments: {err}"));
            }
        };
        if args.path.is_empty() {
            return ToolOutcome::Err("document_read path must not be empty".to_string());
        }
        if args.path.len() > MAX_PATH_BYTES {
            return ToolOutcome::Err(format!("document_read path exceeds {MAX_PATH_BYTES} bytes"));
        }
        if args.path.contains('\0') {
            return ToolOutcome::Err("document_read path must not contain NUL".to_string());
        }
        let Some(workspace) = self.workspace.as_ref() else {
            return ToolOutcome::Err("document_read workspace is unavailable".to_string());
        };
        let read = match workspace.read_file(&args.path, 0, workspace_limits().max_read_bytes) {
            Ok(read) => read,
            Err(err) => return path_outcome(err),
        };
        let extracted = match extract_bytes(&read.data, Some(&args.path), self.config.max_bytes) {
            Ok(doc) => doc,
            Err(err) => return ToolOutcome::Err(err),
        };
        let output = json!({
            "format": extracted.format,
            "text": extracted.text,
            "truncated": extracted.truncated,
        });
        ToolOutcome::Ok(output.to_string())
    }
}

fn path_outcome(err: PathError) -> ToolOutcome {
    match err {
        PathError::EmptyPath
        | PathError::NotRelative
        | PathError::ParentTraversal
        | PathError::NulByte
        | PathError::SecretPattern(_)
        | PathError::DevicePath
        | PathError::SymlinkEscape
        | PathError::SymlinkRefused
        | PathError::IsDirectory
        | PathError::NotDirectory
        | PathError::SpecialFile
        | PathError::RaceDetected => ToolOutcome::Denied(err.to_string()),
        other => ToolOutcome::Err(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    fn enabled_config(max_bytes: usize) -> DocumentConfig {
        DocumentConfig {
            enabled: true,
            max_bytes,
        }
    }

    fn parse_ok(outcome: ToolOutcome) -> Value {
        match outcome {
            ToolOutcome::Ok(text) => serde_json::from_str(&text).expect("valid JSON output"),
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[test]
    fn extracts_every_format() {
        let text = extract_bytes(b"hello world\n", Some("notes.txt"), 0).unwrap();
        assert_eq!(text.format, DocFormat::Text);
        assert_eq!(text.text, "hello world\n");
        assert!(!text.truncated);
        assert_eq!(text.bytes_read, 12);

        let markdown = extract_bytes(b"# Title\n\n- item\n", Some("README.md"), 0).unwrap();
        assert_eq!(markdown.format, DocFormat::Markdown);
        assert_eq!(markdown.text, "# Title\n\n- item\n");

        let json_doc = extract_bytes(br#"{"b":2,"a":[1,3]}"#, Some("data.json"), 0).unwrap();
        assert_eq!(json_doc.format, DocFormat::Json);
        assert!(json_doc.text.contains('\n'), "{}", json_doc.text);
        let parsed: Value = serde_json::from_str(&json_doc.text).unwrap();
        assert_eq!(parsed["a"], json!([1, 3]));
        assert_eq!(parsed["b"], json!(2));

        let csv = extract_bytes(b"a,b\n1,2\n", Some("table.csv"), 0).unwrap();
        assert_eq!(csv.format, DocFormat::Csv);
        assert_eq!(csv.text, "a,b\n1,2\n");

        let tsv = extract_bytes(b"a\tb\n1\t2\n", Some("table.tsv"), 0).unwrap();
        assert_eq!(tsv.format, DocFormat::Csv);
        assert_eq!(tsv.text, "a\tb\n1\t2\n");

        let html = extract_bytes(
            b"<!doctype html><html><head><style>p{color:red}</style><script>alert('x')</script></head><body><p>Hello&nbsp;World &amp; friends</p></body></html>",
            Some("page.html"),
            0,
        )
        .unwrap();
        assert_eq!(html.format, DocFormat::Html);
        assert_eq!(html.text, "Hello World & friends");

        let log = extract_bytes(b"2026-01-01 INFO started\n", Some("app.log"), 0).unwrap();
        assert_eq!(log.format, DocFormat::Log);
        assert_eq!(log.text, "2026-01-01 INFO started\n");
    }

    #[test]
    fn json_invalid_passes_through_and_sniffs_html() {
        let bad = extract_bytes(b"{not json", Some("x.json"), 0).unwrap();
        assert_eq!(bad.format, DocFormat::Json);
        assert_eq!(bad.text, "{not json");

        let sniffed = extract_bytes(b"<html><body>hi</body></html>", None, 0).unwrap();
        assert_eq!(sniffed.format, DocFormat::Html);
        assert_eq!(sniffed.text, "hi");
    }

    #[test]
    fn html_strips_scripts_styles_and_tags() {
        let doc = extract_bytes(
            b"<div>keep <SCRIPT type=\"x\">secret()</SCRIPT> middle <style>.a{}</style> end</div>",
            Some("x.html"),
            0,
        )
        .unwrap();
        assert_eq!(doc.format, DocFormat::Html);
        assert_eq!(doc.text, "keep middle end");
        assert!(!doc.text.contains("secret"));
        assert!(!doc.text.contains(".a"));
        assert!(!doc.text.contains('<'));
    }

    #[test]
    fn binary_documents_are_refused() {
        let err = extract_bytes(b"abc\0def", None, 0).unwrap_err();
        assert_eq!(err, BINARY_DOCUMENT_ERROR);

        let mut noisy = vec![0x01u8; 40];
        noisy.extend_from_slice(b"printable text");
        let err = extract_bytes(&noisy, Some("x.txt"), 0).unwrap_err();
        assert_eq!(err, BINARY_DOCUMENT_ERROR);

        // A small amount of control bytes stays text and is decoded lossily.
        let mostly_text = extract_bytes(b"abc\x01def", None, 0).unwrap();
        assert_eq!(mostly_text.text, "abc\u{1}def");
    }

    #[test]
    fn truncation_respects_char_boundaries() {
        let doc = extract_bytes("abcé123".as_bytes(), Some("x.txt"), 4).unwrap();
        assert!(doc.truncated);
        assert_eq!(doc.text, "abc");
        assert!(doc.text.len() <= 4);

        let doc = extract_bytes(b"0123456789", Some("x.txt"), 4).unwrap();
        assert!(doc.truncated);
        assert_eq!(doc.text, "0123");

        let doc = extract_bytes(b"short", Some("x.txt"), 100).unwrap();
        assert!(!doc.truncated);
        assert_eq!(doc.text, "short");
    }

    #[test]
    fn workspace_escape_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret.txt"), "outside").unwrap();
        symlink(
            outside.path().join("secret.txt"),
            dir.path().join("link.txt"),
        )
        .unwrap();
        let mut tool = DocumentTool::new(dir.path(), enabled_config(0));

        for bad in [
            "../secret.txt",
            "/etc/passwd",
            "sub/../../secret.txt",
            "link.txt",
        ] {
            let outcome = tool.execute("document_read", &json!({ "path": bad }).to_string());
            assert!(
                matches!(outcome, ToolOutcome::Denied(_)),
                "path {bad:?} should be denied, got {outcome:?}"
            );
        }
    }

    #[test]
    fn secret_and_device_names_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".env"), "TOKEN=123").unwrap();
        fs::write(dir.path().join("id_rsa"), "key").unwrap();
        fs::write(dir.path().join("auth.json"), "{}").unwrap();
        fs::write(dir.path().join("cert.pem"), "pem").unwrap();
        let mut tool = DocumentTool::new(dir.path(), enabled_config(0));

        for bad in [".env", "id_rsa", "auth.json", "cert.pem", ".ssh/config"] {
            let outcome = tool.execute("document_read", &json!({ "path": bad }).to_string());
            match outcome {
                ToolOutcome::Denied(reason) => {
                    assert!(
                        reason.contains("secret path denied"),
                        "unexpected denial for {bad:?}: {reason}"
                    );
                }
                other => panic!("expected secret denial for {bad:?}, got {other:?}"),
            }
        }
    }

    #[test]
    fn document_read_outputs_json_and_honours_disabled_and_bad_args() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("doc.json"), r#"{"a":1}"#).unwrap();

        let mut disabled = DocumentTool::new(dir.path(), DocumentConfig::default());
        assert_eq!(
            disabled.execute("document_read", r#"{"path":"doc.json"}"#),
            ToolOutcome::Denied("document tool is disabled".to_string())
        );

        let mut tool = DocumentTool::new(dir.path(), enabled_config(0));
        let output = parse_ok(tool.execute("document_read", r#"{"path":"doc.json"}"#));
        assert_eq!(output["format"], json!("json"));
        assert_eq!(output["truncated"], json!(false));
        assert!(output["text"].as_str().unwrap().contains("\"a\": 1"));
        assert!(output.get("bytes_read").is_none());

        for bad in [
            "not json",
            "[]",
            "{}",
            r#"{"path":"doc.json","extra":true}"#,
            r#"{"path":5}"#,
            r#"{"path":""}"#,
        ] {
            let outcome = tool.execute("document_read", bad);
            assert!(
                matches!(outcome, ToolOutcome::Err(_)),
                "args {bad:?} should be Err, got {outcome:?}"
            );
        }

        assert!(matches!(
            tool.execute("other_tool", r#"{"path":"doc.json"}"#),
            ToolOutcome::Denied(_)
        ));
        assert!(matches!(
            tool.execute("document_read", r#"{"path":"missing.txt"}"#),
            ToolOutcome::Err(_)
        ));
    }

    #[test]
    fn document_read_reports_truncation_and_binary_refusal() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("long.txt"), "0123456789abcdef").unwrap();
        fs::write(dir.path().join("bin.dat"), [0u8, 1, 2, 3]).unwrap();
        let mut tool = DocumentTool::new(dir.path(), enabled_config(8));

        let output = parse_ok(tool.execute("document_read", r#"{"path":"long.txt"}"#));
        assert_eq!(output["format"], json!("text"));
        assert_eq!(output["text"], json!("01234567"));
        assert_eq!(output["truncated"], json!(true));

        let binary = tool.execute("document_read", r#"{"path":"bin.dat"}"#);
        match binary {
            ToolOutcome::Err(reason) => assert!(reason.contains("binary document unsupported")),
            other => panic!("expected binary refusal, got {other:?}"),
        }
    }

    #[test]
    fn spec_describes_document_read() {
        let tool = DocumentTool::new(std::env::temp_dir(), DocumentConfig::default());
        let specs = tool.specs();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].name, "document_read");
        assert_eq!(specs[0].parameters["required"], json!(["path"]));
        assert_eq!(specs[0].parameters["additionalProperties"], json!(false));
    }

    fn build_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        use std::io::Write;
        let mut out: Vec<u8> = Vec::new();
        let mut central: Vec<u8> = Vec::new();
        for (name, data) in entries {
            let local_offset = out.len() as u32;
            let mut enc =
                flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
            enc.write_all(data).unwrap();
            let compressed = enc.finish().unwrap();
            out.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&8u16.to_le_bytes());
            out.extend_from_slice(&[0; 4]);
            out.extend_from_slice(&[0; 4]);
            out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&compressed);
            central.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&8u16.to_le_bytes());
            central.extend_from_slice(&[0; 4]);
            central.extend_from_slice(&[0; 4]);
            central.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&local_offset.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }
        let cd_offset = out.len() as u32;
        let cd_size = central.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn office_formats_detected_by_magic_and_hint() {
        let empty_pdf = b"%PDF-1.4\n%%EOF\n";
        let err = extract_bytes(empty_pdf, Some("x.docx"), 0).unwrap_err();
        assert!(err.contains("text layer"), "{err}");
        let pdf_doc = extract_bytes(
            b"%PDF-1.4\n1 0 obj\n<<>>\nstream\nBT (Hi) Tj ET\nendstream\n%%EOF\n",
            None,
            0,
        )
        .unwrap();
        assert_eq!(pdf_doc.format, DocFormat::Pdf);
        assert_eq!(pdf_doc.text, "Hi");

        let xml =
            r#"<w:document><w:body><w:p><w:r><w:t>Office</w:t></w:r></w:p></w:body></w:document>"#;
        let docx = build_zip(&[("word/document.xml", xml.as_bytes())]);
        let out = extract_bytes(&docx, Some("report.docx"), 0).unwrap();
        assert_eq!(out.format, DocFormat::Docx);
        assert_eq!(out.text, "Office");
        let mime = extract_bytes(
            &docx,
            Some("application/vnd.openxmlformats-officedocument.wordprocessingml.document"),
            0,
        )
        .unwrap();
        assert_eq!(mime.format, DocFormat::Docx);

        let err = extract_bytes(&docx, Some("archive.zip"), 0).unwrap_err();
        assert!(err.contains("unsupported zip"), "{err}");
        let err = extract_bytes(&docx, None, 0).unwrap_err();
        assert!(err.contains("unsupported zip"), "{err}");

        let shared = r#"<sst><si><t>Hello</t></si></sst>"#;
        let sheet = r#"<worksheet><sheetData><row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1"><v>5</v></c></row></sheetData></worksheet>"#;
        let xlsx = build_zip(&[
            ("xl/sharedStrings.xml", shared.as_bytes()),
            ("xl/worksheets/sheet1.xml", sheet.as_bytes()),
        ]);
        let out = extract_bytes(&xlsx, Some("book.xlsx"), 0).unwrap();
        assert_eq!(out.format, DocFormat::Xlsx);
        assert_eq!(out.text, "Hello\t5");

        // Truncation applies to office output on a character boundary.
        let truncated = extract_bytes(&docx, Some("report.docx"), 3).unwrap();
        assert_eq!(truncated.format, DocFormat::Docx);
        assert!(truncated.truncated);
        assert_eq!(truncated.text, "Off");
    }

    #[test]
    fn document_read_handles_pdf_office_files() {
        let dir = tempfile::tempdir().unwrap();
        let pdf = b"%PDF-1.4\nstream\nBT (Hello PDF) Tj ET\nendstream\n%%EOF\n";
        fs::write(dir.path().join("doc.pdf"), pdf).unwrap();
        let mut tool = DocumentTool::new(dir.path(), enabled_config(0));
        let output = parse_ok(tool.execute("document_read", r#"{"path":"doc.pdf"}"#));
        assert_eq!(output["format"], json!("pdf"));
        assert_eq!(output["text"], json!("Hello PDF"));
        assert_eq!(output["truncated"], json!(false));
    }
}
