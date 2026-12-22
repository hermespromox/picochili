//! Office document extraction (Addendum v17): PDF text layer, DOCX, XLSX.
//!
//! Everything here is in-memory and dependency-light:
//!
//! * A minimal ZIP reader parses local headers and the central directory,
//!   supports stored and deflate entries via `flate2`, refuses absolute or
//!   `..` entry names, and bounds archives to [`MAX_ZIP_ENTRIES`] entries,
//!   [`MAX_ENTRY_BYTES`] per entry and [`MAX_TOTAL_BYTES`] total inflated
//!   bytes. Nothing is ever written to disk.
//! * PDF extraction reads only the text layer: it scans `stream...endstream`
//!   pairs, inflates `FlateDecode` streams (skipping other filters and streams
//!   that fail to inflate), and interprets `Tj`, `TJ`, `'` and `"` text
//!   operators including `(...)` escapes and `<hex>` strings. There is no OCR,
//!   no image extraction and no font/cmap remapping.
//! * DOCX reads `word/document.xml` and keeps `w:t` runs, mapping `w:p` to
//!   newlines and `w:tab` to tabs.
//! * XLSX reads `xl/sharedStrings.xml` plus `xl/worksheets/sheet*.xml` sorted
//!   by name and renders rows as TSV lines.

use std::io::Read;

use flate2::read::{DeflateDecoder, ZlibDecoder};

/// Maximum number of entries accepted in a zip archive.
pub const MAX_ZIP_ENTRIES: usize = 500;
/// Maximum inflated size accepted per zip entry (4 MiB).
pub const MAX_ENTRY_BYTES: usize = 4 * 1024 * 1024;
/// Maximum total inflated size accepted across a zip archive (16 MiB).
pub const MAX_TOTAL_BYTES: usize = 16 * 1024 * 1024;
/// Maximum number of PDF streams scanned.
pub const MAX_PDF_STREAMS: usize = 200;
/// Maximum inflated size accepted per PDF stream (4 MiB).
pub const MAX_PDF_STREAM_BYTES: usize = 4 * 1024 * 1024;
/// Maximum total inflated size accepted across PDF streams (16 MiB).
pub const MAX_PDF_TOTAL_BYTES: usize = 16 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Minimal zip reader
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct ZipEntry {
    name: String,
    flags: u16,
    method: u16,
    compressed_size: usize,
    uncompressed_size: usize,
    local_offset: usize,
}

/// In-memory zip archive reader implementing the subset needed for Office
/// documents (central directory + stored/deflate entries).
#[derive(Debug)]
pub struct ZipArchive<'a> {
    data: &'a [u8],
    entries: Vec<ZipEntry>,
    total_read: usize,
}

impl<'a> ZipArchive<'a> {
    pub fn new(data: &'a [u8]) -> Result<Self, String> {
        if data.len() < 22 {
            return Err("corrupted zip: archive is too short".to_string());
        }
        let eocd =
            find_eocd(data).ok_or_else(|| "corrupted zip: missing end record".to_string())?;
        let total_entries = read_u16(data, eocd + 10)? as usize;
        if total_entries > MAX_ZIP_ENTRIES {
            return Err(format!(
                "zip archive has too many entries ({total_entries}, limit {MAX_ZIP_ENTRIES})"
            ));
        }
        let cd_size = read_u32(data, eocd + 12)? as usize;
        let cd_offset = read_u32(data, eocd + 16)? as usize;
        let cd_end = cd_offset
            .checked_add(cd_size)
            .ok_or_else(|| "corrupted zip: central directory overflow".to_string())?;
        if cd_end > data.len() || cd_offset > data.len() {
            return Err("corrupted zip: central directory out of bounds".to_string());
        }

        let mut entries = Vec::with_capacity(total_entries.min(MAX_ZIP_ENTRIES));
        let mut pos = cd_offset;
        let mut seen = 0usize;
        while pos + 4 <= cd_end {
            if data[pos..pos + 4] != [0x50, 0x4b, 0x01, 0x02] {
                return Err("corrupted zip: bad central directory entry".to_string());
            }
            if seen >= MAX_ZIP_ENTRIES {
                return Err(format!(
                    "zip archive has too many entries (limit {MAX_ZIP_ENTRIES})"
                ));
            }
            if pos + 46 > cd_end {
                return Err("corrupted zip: truncated central directory entry".to_string());
            }
            let flags = read_u16(data, pos + 8)?;
            let method = read_u16(data, pos + 10)?;
            let compressed_size = read_u32(data, pos + 20)? as usize;
            let uncompressed_size = read_u32(data, pos + 24)? as usize;
            let name_len = read_u16(data, pos + 28)? as usize;
            let extra_len = read_u16(data, pos + 30)? as usize;
            let comment_len = read_u16(data, pos + 32)? as usize;
            let local_offset = read_u32(data, pos + 42)? as usize;
            let name_start = pos + 46;
            let name_end = name_start
                .checked_add(name_len)
                .ok_or_else(|| "corrupted zip: entry name overflow".to_string())?;
            if name_end > cd_end {
                return Err("corrupted zip: entry name out of bounds".to_string());
            }
            let name = String::from_utf8_lossy(&data[name_start..name_end]).into_owned();
            validate_entry_name(&name)?;
            if flags & 0x0001 != 0 {
                return Err(format!(
                    "encrypted zip entries are not supported (entry `{name}`)"
                ));
            }
            entries.push(ZipEntry {
                name,
                flags,
                method,
                compressed_size,
                uncompressed_size,
                local_offset,
            });
            seen += 1;
            pos = name_end
                .checked_add(extra_len)
                .and_then(|p| p.checked_add(comment_len))
                .ok_or_else(|| "corrupted zip: entry size overflow".to_string())?;
            if pos > cd_end {
                return Err("corrupted zip: central directory entry out of bounds".to_string());
            }
        }
        if seen != total_entries {
            return Err("corrupted zip: entry count mismatch".to_string());
        }
        Ok(Self {
            data,
            entries,
            total_read: 0,
        })
    }

    /// Entry names in archive order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|entry| entry.name.as_str())
    }

    /// Read and decompress one entry, enforcing size caps.
    pub fn read_entry(&mut self, name: &str) -> Result<Vec<u8>, String> {
        let entry = self
            .entries
            .iter()
            .find(|entry| entry.name == name)
            .cloned()
            .ok_or_else(|| format!("zip entry `{name}` not found"))?;
        if entry.uncompressed_size > MAX_ENTRY_BYTES {
            return Err(format!(
                "zip entry `{name}` exceeds 4 MiB limit ({})",
                entry.uncompressed_size
            ));
        }
        let off = entry.local_offset;
        if off + 30 > self.data.len() {
            return Err(format!(
                "corrupted zip: local header for `{name}` out of bounds"
            ));
        }
        if self.data[off..off + 4] != [0x50, 0x4b, 0x03, 0x04] {
            return Err(format!("corrupted zip: bad local header for `{name}`"));
        }
        let local_flags = read_u16(self.data, off + 6)?;
        if local_flags & 0x0001 != 0 || entry.flags & 0x0001 != 0 {
            return Err("encrypted zip entries are not supported".to_string());
        }
        let name_len = read_u16(self.data, off + 26)? as usize;
        let extra_len = read_u16(self.data, off + 28)? as usize;
        let data_start = off
            .checked_add(30)
            .and_then(|p| p.checked_add(name_len))
            .and_then(|p| p.checked_add(extra_len))
            .ok_or_else(|| "corrupted zip: local header overflow".to_string())?;
        let data_end = data_start
            .checked_add(entry.compressed_size)
            .ok_or_else(|| "corrupted zip: entry data overflow".to_string())?;
        if data_end > self.data.len() {
            return Err(format!("corrupted zip: data for `{name}` out of bounds"));
        }
        let compressed = &self.data[data_start..data_end];
        let out = match entry.method {
            0 => {
                if compressed.len() > MAX_ENTRY_BYTES {
                    return Err(format!("zip entry `{name}` exceeds 4 MiB limit"));
                }
                compressed.to_vec()
            }
            8 => {
                let mut decoder = DeflateDecoder::new(compressed);
                let mut out = Vec::new();
                let mut limited = (&mut decoder).take(MAX_ENTRY_BYTES as u64 + 1);
                limited
                    .read_to_end(&mut out)
                    .map_err(|err| format!("corrupted zip: failed to inflate `{name}`: {err}"))?;
                if out.len() > MAX_ENTRY_BYTES {
                    return Err(format!(
                        "zip bomb refused: entry `{name}` exceeds 4 MiB limit"
                    ));
                }
                out
            }
            other => {
                return Err(format!(
                    "unsupported zip compression method {other} for `{name}`"
                ));
            }
        };
        self.total_read = self
            .total_read
            .checked_add(out.len())
            .ok_or_else(|| "zip archive total size overflow".to_string())?;
        if self.total_read > MAX_TOTAL_BYTES {
            return Err("zip bomb refused: archive total size exceeds 16 MiB limit".to_string());
        }
        Ok(out)
    }
}

fn validate_entry_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.contains('\0') {
        return Err("zip entry name refused: empty or NUL".to_string());
    }
    if name.starts_with('/') || name.starts_with('\\') || name.contains('\\') {
        return Err(format!(
            "zip slip refused: absolute or unsafe entry name `{name}`"
        ));
    }
    if name.len() >= 2 && name.as_bytes()[1] == b':' {
        return Err(format!(
            "zip slip refused: drive-qualified entry name `{name}`"
        ));
    }
    if name.split('/').any(|part| part == "..") {
        return Err(format!(
            "zip slip refused: parent traversal in entry name `{name}`"
        ));
    }
    Ok(())
}

fn find_eocd(data: &[u8]) -> Option<usize> {
    let sig = [0x50, 0x4b, 0x05, 0x06];
    let start = data.len().saturating_sub(22 + 65535);
    let mut found = None;
    let mut i = start;
    while i + 22 <= data.len() {
        if data[i..i + 4] == sig {
            let comment_len = u16::from_le_bytes([data[i + 20], data[i + 21]]) as usize;
            if i + 22 + comment_len == data.len() {
                found = Some(i);
            }
        }
        i += 1;
    }
    found
}

fn read_u16(data: &[u8], pos: usize) -> Result<u16, String> {
    let bytes = data
        .get(pos..pos + 2)
        .ok_or_else(|| "corrupted zip: unexpected end of data".to_string())?;
    Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn read_u32(data: &[u8], pos: usize) -> Result<u32, String> {
    let bytes = data
        .get(pos..pos + 4)
        .ok_or_else(|| "corrupted zip: unexpected end of data".to_string())?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

// ---------------------------------------------------------------------------
// PDF text layer
// ---------------------------------------------------------------------------

/// Extract the text layer of a PDF. Image-only PDFs yield an error explaining
/// that OCR is not supported.
pub fn extract_pdf(data: &[u8]) -> Result<String, String> {
    if find_subslice(data, b"/Encrypt").is_some() {
        return Err("encrypted or password-protected PDF documents are not supported".to_string());
    }
    let mut out = String::new();
    let mut streams = 0usize;
    let mut total_inflated = 0usize;
    let mut pos = 0usize;
    while streams < MAX_PDF_STREAMS {
        let Some(rel) = find_subslice(&data[pos..], b"stream") else {
            break;
        };
        let idx = pos + rel;
        // Ignore the `stream` inside `endstream`.
        if idx >= 3 && &data[idx - 3..idx] == b"end" {
            pos = idx + 6;
            continue;
        }
        let after_kw = idx + 6;
        if after_kw < data.len() && !matches!(data[after_kw], b'\r' | b'\n' | b' ' | b'\t') {
            pos = after_kw;
            continue;
        }
        streams += 1;
        let dict_start = dict_window_start(data, idx);
        let dict = &data[dict_start..idx];
        let has_flate = find_subslice(dict, b"FlateDecode").is_some();
        let has_filter = find_subslice(dict, b"/Filter").is_some();
        if has_filter && !has_flate {
            // Filters such as DCTDecode/JPXDecode are not text streams we can decode.
            pos = after_kw;
            continue;
        }
        let mut data_start = after_kw;
        if data_start < data.len() && data[data_start] == b'\r' {
            data_start += 1;
        }
        if data_start < data.len() && data[data_start] == b'\n' {
            data_start += 1;
        }
        let Some(end_rel) = find_subslice(&data[data_start..], b"endstream") else {
            break;
        };
        let end_idx = data_start + end_rel;
        let raw = &data[data_start..end_idx];
        let content: Option<Vec<u8>> = if has_flate {
            let mut decoder = ZlibDecoder::new(raw);
            let mut inflated = Vec::new();
            let mut limited = (&mut decoder).take(MAX_PDF_STREAM_BYTES as u64 + 1);
            match limited.read_to_end(&mut inflated) {
                Ok(_) if inflated.len() <= MAX_PDF_STREAM_BYTES => {
                    if total_inflated + inflated.len() > MAX_PDF_TOTAL_BYTES {
                        break;
                    }
                    total_inflated += inflated.len();
                    Some(inflated)
                }
                _ => None,
            }
        } else {
            Some(raw.to_vec())
        };
        if let Some(content) = content {
            let text = extract_pdf_content(&content);
            append_pdf_text(&mut out, &text, false);
        }
        pos = end_idx + 9;
    }
    let trimmed = out.trim().to_string();
    if trimmed.is_empty() {
        return Err(
            "no extractable text layer in PDF (text layer only; OCR and images are not supported)"
                .to_string(),
        );
    }
    Ok(trimmed)
}

fn dict_window_start(data: &[u8], stream_idx: usize) -> usize {
    let floor = stream_idx.saturating_sub(4096);
    let window = &data[floor..stream_idx];
    // Prefer the last dictionary opener before the stream keyword.
    if let Some(rel) = rfind_subslice(window, b"<<") {
        let candidate = floor + rel;
        // Ensure the dictionary does not start inside a previous stream.
        if let Some(prev) = rfind_subslice(&data[floor..candidate], b"endstream") {
            return floor + prev + 9;
        }
        return candidate;
    }
    floor
}

fn append_pdf_text(out: &mut String, chunk: &str, newline_before: bool) {
    let chunk = chunk.trim();
    if chunk.is_empty() {
        return;
    }
    if newline_before && !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    } else if !out.is_empty() && !out.chars().last().is_some_and(char::is_whitespace) {
        out.push(' ');
    }
    out.push_str(chunk);
}

enum PdfPart {
    Str(String),
    Num(f64),
}

fn extract_pdf_content(bytes: &[u8]) -> String {
    let mut out = String::new();
    let mut parts: Vec<PdfPart> = Vec::new();
    let mut in_array = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            0 | b'\t' | b'\n' | 0x0c | b'\r' | b' ' => {
                i += 1;
            }
            b'%' => {
                while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                    i += 1;
                }
            }
            b'(' => {
                let (text, next) = parse_pdf_literal(bytes, i + 1);
                parts.push(PdfPart::Str(text));
                i = next;
            }
            b'<' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'<' {
                    i += 2;
                } else {
                    let (text, next) = parse_pdf_hex(bytes, i + 1);
                    parts.push(PdfPart::Str(text));
                    i = next;
                }
            }
            b'>' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'>' {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            b'[' => {
                in_array = true;
                parts.clear();
                i += 1;
            }
            b']' => {
                in_array = false;
                i += 1;
            }
            b'/' => {
                i += 1;
                while i < bytes.len() && !is_pdf_delimiter(bytes[i]) {
                    i += 1;
                }
            }
            _ if is_pdf_delimiter(b) => {
                i += 1;
            }
            _ => {
                let start = i;
                while i < bytes.len() && !is_pdf_delimiter(bytes[i]) {
                    i += 1;
                }
                let token = String::from_utf8_lossy(&bytes[start..i]).into_owned();
                if let Ok(num) = token.parse::<f64>() {
                    if in_array {
                        parts.push(PdfPart::Num(num));
                    }
                    continue;
                }
                match token.as_str() {
                    "Tj" | "'" | "\"" => {
                        let joined = parts
                            .iter()
                            .filter_map(|part| match part {
                                PdfPart::Str(s) => Some(s.as_str()),
                                PdfPart::Num(_) => None,
                            })
                            .collect::<Vec<_>>()
                            .join(" ");
                        append_pdf_text(&mut out, &joined, token == "'" || token == "\"");
                        parts.clear();
                    }
                    "TJ" => {
                        let mut chunk = String::new();
                        for part in parts.drain(..) {
                            match part {
                                PdfPart::Str(s) => chunk.push_str(&s),
                                PdfPart::Num(n) if n < -100.0 => chunk.push(' '),
                                PdfPart::Num(_) => {}
                            }
                        }
                        append_pdf_text(&mut out, &chunk, false);
                    }
                    _ => {
                        parts.clear();
                    }
                }
            }
        }
    }
    out
}

fn is_pdf_delimiter(b: u8) -> bool {
    matches!(
        b,
        b' ' | b'\t'
            | b'\r'
            | b'\n'
            | 0x0c
            | 0
            | b'('
            | b')'
            | b'<'
            | b'>'
            | b'['
            | b']'
            | b'{'
            | b'}'
            | b'/'
            | b'%'
    )
}

fn parse_pdf_literal(bytes: &[u8], mut i: usize) -> (String, usize) {
    let mut out: Vec<u8> = Vec::new();
    let mut depth = 1usize;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'\\' => {
                i += 1;
                if i >= bytes.len() {
                    break;
                }
                let esc = bytes[i];
                match esc {
                    b'n' => {
                        out.push(b'\n');
                        i += 1;
                    }
                    b'r' => {
                        out.push(b'\r');
                        i += 1;
                    }
                    b't' => {
                        out.push(b'\t');
                        i += 1;
                    }
                    b'b' => {
                        out.push(8);
                        i += 1;
                    }
                    b'f' => {
                        out.push(12);
                        i += 1;
                    }
                    b'(' | b')' | b'\\' => {
                        out.push(esc);
                        i += 1;
                    }
                    b'\r' => {
                        i += 1;
                        if i < bytes.len() && bytes[i] == b'\n' {
                            i += 1;
                        }
                    }
                    b'\n' => {
                        i += 1;
                    }
                    b'0'..=b'7' => {
                        let mut value = 0u32;
                        let mut count = 0;
                        while i < bytes.len() && count < 3 && (b'0'..=b'7').contains(&bytes[i]) {
                            value = value * 8 + (bytes[i] - b'0') as u32;
                            i += 1;
                            count += 1;
                        }
                        out.push((value & 0xff) as u8);
                    }
                    other => {
                        out.push(other);
                        i += 1;
                    }
                }
            }
            b'(' => {
                depth += 1;
                out.push(b'(');
                i += 1;
            }
            b')' => {
                depth -= 1;
                i += 1;
                if depth == 0 {
                    break;
                }
                out.push(b')');
            }
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    (bytes_to_pdf_string(&out), i)
}

fn parse_pdf_hex(bytes: &[u8], mut i: usize) -> (String, usize) {
    let mut nibbles: Vec<u8> = Vec::new();
    while i < bytes.len() && bytes[i] != b'>' {
        let b = bytes[i];
        if let Some(val) = hex_value(b) {
            nibbles.push(val);
        }
        i += 1;
    }
    if i < bytes.len() {
        i += 1;
    }
    let mut out = Vec::with_capacity(nibbles.len().div_ceil(2));
    let mut pairs = nibbles.chunks_exact(2);
    for pair in &mut pairs {
        out.push((pair[0] << 4) | pair[1]);
    }
    if let Some(rest) = pairs.remainder().first() {
        out.push(rest << 4);
    }
    (bytes_to_pdf_string(&out), i)
}

fn bytes_to_pdf_string(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| b as char).collect()
}

fn hex_value(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn rfind_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .rposition(|window| window == needle)
}

// ---------------------------------------------------------------------------
// DOCX
// ---------------------------------------------------------------------------

/// Extract text from a DOCX archive (`word/document.xml`).
pub fn extract_docx(data: &[u8]) -> Result<String, String> {
    let mut zip = ZipArchive::new(data)?;
    let xml = zip.read_entry("word/document.xml").map_err(|err| {
        if err.contains("not found") {
            "not a Word document: missing word/document.xml".to_string()
        } else {
            err
        }
    })?;
    let xml = String::from_utf8_lossy(&xml);
    Ok(docx_xml_to_text(&xml))
}

fn docx_xml_to_text(xml: &str) -> String {
    let mut out = String::new();
    let bytes = xml.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let Some(rel) = xml[i..].find('<') else {
            break;
        };
        let lt = i + rel;
        let Some(gt_rel) = xml[lt..].find('>') else {
            break;
        };
        let gt = lt + gt_rel;
        let tag = xml[lt + 1..gt].trim();
        let closing = tag.starts_with('/');
        let name = tag
            .trim_start_matches('/')
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .unwrap_or("");
        if (closing || tag.ends_with('/')) && name == "w:p" {
            if !out.ends_with('\n') {
                out.push('\n');
            }
        } else if !closing && name == "w:tab" {
            out.push('\t');
        } else if !closing && name == "w:br" {
            out.push('\n');
        } else if !closing && name == "w:t" && !tag.ends_with('/') {
            let content_start = gt + 1;
            if let Some(close_rel) = xml[content_start..].find("</w:t>") {
                let close = content_start + close_rel;
                out.push_str(&decode_xml_entities(&xml[content_start..close]));
                i = close + "</w:t>".len();
                continue;
            } else {
                break;
            }
        }
        i = gt + 1;
    }
    out.trim_matches('\n').to_string()
}

// ---------------------------------------------------------------------------
// XLSX
// ---------------------------------------------------------------------------

/// Extract text from an XLSX archive as TSV lines (one line per row, one tab
/// per cell). Multiple worksheets are emitted in sorted sheet-name order.
pub fn extract_xlsx(data: &[u8]) -> Result<String, String> {
    let mut zip = ZipArchive::new(data)?;
    let shared = match zip.read_entry("xl/sharedStrings.xml") {
        Ok(bytes) => parse_shared_strings(&String::from_utf8_lossy(&bytes)),
        Err(err) if err.contains("not found") => Vec::new(),
        Err(err) => return Err(err),
    };
    let mut sheets: Vec<String> = zip
        .names()
        .filter(|name| name.starts_with("xl/worksheets/sheet") && name.ends_with(".xml"))
        .map(str::to_string)
        .collect();
    sheets.sort();
    if sheets.is_empty() {
        return Err("not an Excel workbook: missing xl/worksheets/sheet*.xml".to_string());
    }
    let mut rendered: Vec<String> = Vec::new();
    for sheet in sheets {
        let bytes = zip.read_entry(&sheet)?;
        let xml = String::from_utf8_lossy(&bytes);
        let text = parse_sheet_xml(&xml, &shared);
        if !text.is_empty() {
            rendered.push(text);
        }
    }
    Ok(rendered.join("\n"))
}

fn parse_shared_strings(xml: &str) -> Vec<String> {
    let mut strings = Vec::new();
    let mut i = 0usize;
    while let Some(rel_start) = find_tag(xml, i, "si") {
        let (start, gt, self_closing) = rel_start;
        if self_closing {
            strings.push(String::new());
            i = gt + 1;
            continue;
        }
        let content_start = gt + 1;
        let Some(close_rel) = xml[content_start..].find("</si>") else {
            break;
        };
        let close = content_start + close_rel;
        let segment = &xml[content_start..close];
        let mut text = String::new();
        collect_t_text(segment, &mut text);
        strings.push(decode_xml_entities(&text));
        i = close + "</si>".len();
        let _ = start;
    }
    strings
}

/// Find an opening tag `<name ...>` or `<name/>` starting at or after `from`.
/// Returns `(tag_start, gt_pos, self_closing)`.
fn find_tag(xml: &str, from: usize, name: &str) -> Option<(usize, usize, bool)> {
    let bytes = xml.as_bytes();
    let mut i = from;
    while i < bytes.len() {
        let rel = xml[i..].find('<')?;
        let lt = i + rel;
        if lt + 1 >= bytes.len() {
            return None;
        }
        let after = &xml[lt + 1..];
        if after.starts_with('/') {
            i = lt + 1;
            continue;
        }
        if let Some(rest) = after.strip_prefix(name) {
            let boundary = rest
                .chars()
                .next()
                .is_some_and(|c| c.is_whitespace() || c == '>' || c == '/');
            if boundary {
                let gt_rel = xml[lt..].find('>')?;
                let gt = lt + gt_rel;
                let inner = xml[lt + 1..gt].trim_end();
                let self_closing = inner.ends_with('/');
                return Some((lt, gt, self_closing));
            }
        }
        i = lt + 1;
    }
    None
}

fn collect_t_text(xml: &str, out: &mut String) {
    let mut i = 0usize;
    while let Some((_start, gt, self_closing)) = find_tag(xml, i, "t") {
        if self_closing {
            i = gt + 1;
            continue;
        }
        let content_start = gt + 1;
        let Some(close_rel) = xml[content_start..].find("</t>") else {
            break;
        };
        let close = content_start + close_rel;
        out.push_str(&xml[content_start..close]);
        i = close + "</t>".len();
    }
}

fn parse_sheet_xml(xml: &str, shared: &[String]) -> String {
    let mut rows: Vec<String> = Vec::new();
    let mut i = 0usize;
    while let Some((_start, gt, self_closing)) = find_tag(xml, i, "row") {
        if self_closing {
            i = gt + 1;
            continue;
        }
        let content_start = gt + 1;
        let Some(close) = xml[content_start..]
            .find("</row>")
            .map(|rel| content_start + rel)
        else {
            break;
        };
        let segment = &xml[content_start..close];
        let cells = parse_row_cells(segment, shared);
        if !cells.is_empty() {
            rows.push(cells.join("\t"));
        }
        i = close + 6;
        if i > xml.len() {
            break;
        }
    }
    rows.join("\n")
}

fn parse_row_cells(row_xml: &str, shared: &[String]) -> Vec<String> {
    let mut cells = Vec::new();
    let mut i = 0usize;
    while let Some((tag_start, gt, self_closing)) = find_tag(row_xml, i, "c") {
        if self_closing {
            cells.push(String::new());
            i = gt + 1;
            continue;
        }
        let content_start = gt + 1;
        let Some(close_rel) = row_xml[content_start..].find("</c>") else {
            break;
        };
        let close = content_start + close_rel;
        let content = &row_xml[content_start..close];
        let attrs = &row_xml[tag_start + 1..gt];
        let cell_type = attribute_value(attrs, "t").unwrap_or_default();
        let value = match cell_type.as_str() {
            "s" => extract_tag_text(content, "v")
                .and_then(|raw| raw.trim().parse::<usize>().ok())
                .and_then(|idx| shared.get(idx).cloned())
                .unwrap_or_default(),
            "inlineStr" => {
                let mut text = String::new();
                collect_t_text(content, &mut text);
                decode_xml_entities(&text)
            }
            _ => decode_xml_entities(&extract_tag_text(content, "v").unwrap_or_default()),
        };
        cells.push(value);
        i = close + "</c>".len();
    }
    cells
}

fn extract_tag_text(xml: &str, tag: &str) -> Option<String> {
    let (_start, gt, self_closing) = find_tag(xml, 0, tag)?;
    if self_closing {
        return Some(String::new());
    }
    let content_start = gt + 1;
    let close_pat = format!("</{tag}>");
    let close = xml[content_start..].find(&close_pat)? + content_start;
    Some(xml[content_start..close].to_string())
}

fn attribute_value(attrs: &str, name: &str) -> Option<String> {
    let needle = format!("{name}=\"");
    let start = attrs.find(&needle)? + needle.len();
    let end = attrs[start..].find('"')? + start;
    Some(attrs[start..end].to_string())
}

fn decode_xml_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        if input.as_bytes()[i] == b'&' {
            if let Some(semi_rel) = input[i..].find(';') {
                let semi = i + semi_rel;
                let entity = &input[i + 1..semi];
                let decoded = match entity {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                        u32::from_str_radix(&entity[2..], 16)
                            .ok()
                            .and_then(char::from_u32)
                    }
                    _ if entity.starts_with('#') => {
                        entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                    }
                    _ => None,
                };
                if let Some(ch) = decoded {
                    out.push(ch);
                    i = semi + 1;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap_or('\u{fffd}');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::{DeflateEncoder, ZlibEncoder};
    use flate2::Compression;
    use std::io::Write;

    struct ZipSpec<'a> {
        name: &'a str,
        data: &'a [u8],
        deflate: bool,
        flags: u16,
        declared_uncomp: Option<u32>,
    }

    impl<'a> ZipSpec<'a> {
        fn stored(name: &'a str, data: &'a [u8]) -> Self {
            Self {
                name,
                data,
                deflate: false,
                flags: 0,
                declared_uncomp: None,
            }
        }
        fn deflated(name: &'a str, data: &'a [u8]) -> Self {
            Self {
                name,
                data,
                deflate: true,
                flags: 0,
                declared_uncomp: None,
            }
        }
    }

    fn deflate(data: &[u8]) -> Vec<u8> {
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
        enc.write_all(data).unwrap();
        enc.finish().unwrap()
    }

    fn make_zip(specs: &[ZipSpec<'_>]) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        let mut central: Vec<u8> = Vec::new();
        for spec in specs {
            let local_offset = out.len() as u32;
            let compressed = if spec.deflate {
                deflate(spec.data)
            } else {
                spec.data.to_vec()
            };
            let method: u16 = if spec.deflate { 8 } else { 0 };
            let uncomp = spec.declared_uncomp.unwrap_or(spec.data.len() as u32);
            out.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&spec.flags.to_le_bytes());
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&[0; 4]);
            out.extend_from_slice(&[0; 4]);
            out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
            out.extend_from_slice(&uncomp.to_le_bytes());
            out.extend_from_slice(&(spec.name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(spec.name.as_bytes());
            out.extend_from_slice(&compressed);

            central.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&spec.flags.to_le_bytes());
            central.extend_from_slice(&method.to_le_bytes());
            central.extend_from_slice(&[0; 4]);
            central.extend_from_slice(&[0; 4]);
            central.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
            central.extend_from_slice(&uncomp.to_le_bytes());
            central.extend_from_slice(&(spec.name.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&local_offset.to_le_bytes());
            central.extend_from_slice(spec.name.as_bytes());
        }
        let cd_offset = out.len() as u32;
        let cd_size = central.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(specs.len() as u16).to_le_bytes());
        out.extend_from_slice(&(specs.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn pdf_with_content(content: &[u8], flate: bool) -> Vec<u8> {
        let mut pdf = b"%PDF-1.4\n1 0 obj\n".to_vec();
        if flate {
            let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
            enc.write_all(content).unwrap();
            let compressed = enc.finish().unwrap();
            pdf.extend_from_slice(
                format!(
                    "<< /Filter /FlateDecode /Length {} >>\nstream\n",
                    compressed.len()
                )
                .as_bytes(),
            );
            pdf.extend_from_slice(&compressed);
        } else {
            pdf.extend_from_slice(format!("<< /Length {} >>\nstream\n", content.len()).as_bytes());
            pdf.extend_from_slice(content);
        }
        pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");
        pdf
    }

    fn docx_fixture() -> Vec<u8> {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
<w:body>
<w:p><w:r><w:t>Hello</w:t></w:r><w:r><w:tab/><w:t xml:space="preserve">&amp; World</w:t></w:r></w:p>
<w:p><w:r><w:t>Second line</w:t></w:r></w:p>
</w:body></w:document>"#;
        make_zip(&[ZipSpec::deflated("word/document.xml", xml.as_bytes())])
    }

    fn xlsx_fixture() -> Vec<u8> {
        let shared = r#"<?xml version="1.0" encoding="UTF-8"?>
<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="3" uniqueCount="3">
<si><t>Name</t></si><si><t>Value</t></si><si><t>Alpha</t></si></sst>"#;
        let sheet1 = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>
<row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c></row>
<row r="2"><c r="A2" t="s"><v>2</v></c><c r="B2"><v>42</v></c></row>
</sheetData></worksheet>"#;
        let sheet2 = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>
<row r="1"><c r="A1" t="inlineStr"><is><t>Inline</t></is></c><c r="B1"><v>7</v></c></row>
</sheetData></worksheet>"#;
        make_zip(&[
            ZipSpec::stored("xl/sharedStrings.xml", shared.as_bytes()),
            ZipSpec::deflated("xl/worksheets/sheet1.xml", sheet1.as_bytes()),
            ZipSpec::deflated("xl/worksheets/sheet2.xml", sheet2.as_bytes()),
        ])
    }

    #[test]
    fn pdf_extracts_plain_and_escaped_text() {
        let pdf = pdf_with_content(b"BT /F1 12 Tf (Hello \\(PDF\\)) Tj T* (World) Tj ET", false);
        let text = extract_pdf(&pdf).unwrap();
        assert_eq!(text, "Hello (PDF) World");
    }

    #[test]
    fn pdf_extracts_flate_streams_tj_and_hex() {
        let pdf = pdf_with_content(
            b"BT [(Hel) -20 (lo) -300 (World)] TJ [<4869> <21>] TJ ET",
            true,
        );
        let text = extract_pdf(&pdf).unwrap();
        assert_eq!(text, "Hello World Hi!");
    }

    #[test]
    fn pdf_image_only_and_encrypted_errors() {
        let image_only = pdf_with_content(b"q 100 0 0 100 0 0 cm /Im1 Do Q", false);
        let err = extract_pdf(&image_only).unwrap_err();
        assert!(err.contains("text layer") && err.contains("OCR"), "{err}");

        let encrypted = b"%PDF-1.4\n1 0 obj\n<< /Filter /Standard >>\nendobj\ntrailer\n<< /Encrypt 1 0 R >>\n%%EOF";
        let err = extract_pdf(encrypted).unwrap_err();
        assert!(err.contains("encrypted"), "{err}");
    }

    #[test]
    fn docx_extracts_paragraphs_tabs_and_entities() {
        let docx = docx_fixture();
        let text = extract_docx(&docx).unwrap();
        assert_eq!(text, "Hello\t& World\nSecond line");
    }

    #[test]
    fn xlsx_extracts_shared_and_inline_strings_sorted() {
        let xlsx = xlsx_fixture();
        let text = extract_xlsx(&xlsx).unwrap();
        assert_eq!(text, "Name\tValue\nAlpha\t42\nInline\t7");
    }

    #[test]
    fn corrupted_and_unsupported_zip_errors() {
        let err = ZipArchive::new(b"not a zip").unwrap_err();
        assert!(err.contains("corrupted zip"), "{err}");

        let mut docx = docx_fixture();
        docx.truncate(docx.len() - 8);
        assert!(ZipArchive::new(&docx).is_err());

        let zip = make_zip(&[ZipSpec::stored("hello.txt", b"hi")]);
        let err = extract_docx(&zip).unwrap_err();
        assert!(err.contains("word/document.xml"), "{err}");
        let err = extract_xlsx(&zip).unwrap_err();
        assert!(err.contains("sheet"), "{err}");
    }

    #[test]
    fn zip_slip_names_are_refused() {
        for name in [
            "../evil.txt",
            "/etc/passwd",
            "a/../../b.txt",
            "C:/x.txt",
            "a\\b.txt",
        ] {
            let zip = make_zip(&[ZipSpec::stored(name, b"x")]);
            let err = ZipArchive::new(&zip).unwrap_err();
            assert!(
                err.contains("zip slip") || err.contains("refused"),
                "name {name:?}: {err}"
            );
        }
    }

    #[test]
    fn zip_encrypted_and_caps_are_enforced() {
        let encrypted = make_zip(&[ZipSpec {
            flags: 1,
            ..ZipSpec::stored("word/document.xml", b"<w:document/>")
        }]);
        let err = ZipArchive::new(&encrypted).unwrap_err();
        assert!(err.contains("encrypted"), "{err}");

        let declared_big = make_zip(&[ZipSpec {
            declared_uncomp: Some(MAX_ENTRY_BYTES as u32 + 1),
            ..ZipSpec::stored("big.bin", b"x")
        }]);
        let mut archive = ZipArchive::new(&declared_big).unwrap();
        let err = archive.read_entry("big.bin").unwrap_err();
        assert!(err.contains("4 MiB"), "{err}");

        let zeros = vec![0u8; MAX_ENTRY_BYTES + 1024];
        let bomb = make_zip(&[ZipSpec {
            declared_uncomp: Some(16),
            ..ZipSpec::deflated("bomb.bin", &zeros)
        }]);
        let mut archive = ZipArchive::new(&bomb).unwrap();
        let err = archive.read_entry("bomb.bin").unwrap_err();
        assert!(err.contains("zip bomb"), "{err}");
    }

    #[test]
    fn zip_entry_count_and_total_caps() {
        let names: Vec<String> = (0..=MAX_ZIP_ENTRIES).map(|i| format!("f{i}")).collect();
        let specs: Vec<ZipSpec<'_>> = names
            .iter()
            .map(|name| ZipSpec::stored(name, b"x"))
            .collect();
        let zip = make_zip(&specs);
        let err = ZipArchive::new(&zip).unwrap_err();
        assert!(err.contains("too many entries"), "{err}");

        // Five 3.5 MiB entries stay under the per-entry cap but exceed 16 MiB total.
        let chunk = vec![b'a'; 3_500_000];
        let specs: Vec<ZipSpec<'_>> = (0..5).map(|_| ZipSpec::deflated("chunk", &chunk)).collect();
        let zip = make_zip(&specs);
        let mut archive = ZipArchive::new(&zip).unwrap();
        let mut err = String::new();
        for _ in 0..5 {
            match archive.read_entry("chunk") {
                Ok(_) => {}
                Err(e) => {
                    err = e;
                    break;
                }
            }
        }
        assert!(err.contains("16 MiB"), "{err}");
    }
}
