//! Flexible transcript & OCR capture recorder supporting Markdown (.md), Plain Text (.txt),
//! and CSV (.csv) with customizable file prefix and date/time patterns.

use std::fmt::Write as _;
use std::path::PathBuf;

use chrono::{DateTime, Local, Timelike};
use tokio::io::AsyncWriteExt;

use crate::prefs::default_downloads_dir;

#[derive(Debug, Clone)]
pub struct RecordOptions<'a> {
    pub kind_title: &'a str,
    pub lang_label: &'a str,
    pub lang_value: &'a str,
    pub dir: &'a str,
    pub prefix: &'a str,
    pub datetime_format: &'a str,
    pub file_format: &'a str,
    pub include_secondary: bool,
    /// When `false` (speech transcript): `src` is primary, `dst` is optional translation.
    /// When `true` (OCR capture): `dst` is primary translation, `src` is optional source text.
    pub primary_is_translation: bool,
}

#[derive(Default)]
pub struct TranscriptWriter {
    file_path: Option<PathBuf>,
    initialized: bool,
    /// `(dir, prefix, datetime_format, file_format)` the open file was named from.
    target: [String; 4],
}

impl TranscriptWriter {
    pub fn reset(&mut self) {
        self.file_path = None;
        self.initialized = false;
    }

    pub async fn append(
        &mut self,
        opts: &RecordOptions<'_>,
        src: &str,
        dst: Option<&str>,
    ) -> Result<PathBuf, String> {
        let now = Local::now();
        let fmt = normalize_file_format(opts.file_format);

        // An utterance still in flight when settings change arrives with the old options; without this
        // check it would pin the old file and later entries would land there in the new format.
        let target = [opts.dir, opts.prefix, opts.datetime_format, fmt].map(str::to_owned);
        if self.target != target {
            self.reset();
            self.target = target;
        }

        // Every time: the folder may have been moved or deleted while recording.
        let dir = expand_dir(opts.dir);
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| format!("기록 폴더 생성 실패 ({}): {e}", dir.display()))?;
        if self.file_path.is_none() {
            let filename =
                build_record_filename(opts.prefix, opts.datetime_format, fmt, now);
            self.file_path = Some(dir.join(filename));
            self.initialized = false;
        }

        let path = self.file_path.clone().expect("file_path initialized");
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .await
            .map_err(|e| format!("기록 파일 열기 실패 ({}): {e}", path.display()))?;

        let has_content = file.metadata().await.is_ok_and(|m| m.len() > 0);
        if !self.initialized || !has_content {
            // Date-only name patterns reopen an existing file. A new md/txt section header is fine there,
            // but a second CSV header (with BOM) would be a bogus data row.
            if fmt != "csv" || !has_content {
                let header = build_header(opts, fmt, now);
                file.write_all(header.as_bytes())
                    .await
                    .map_err(|e| format!("기록 쓰기 실패: {e}"))?;
            }
            self.initialized = true;
        }

        let entry = build_entry(opts, fmt, now, src, dst);
        file.write_all(entry.as_bytes())
            .await
            .map_err(|e| format!("기록 쓰기 실패: {e}"))?;
        // tokio buffers file writes: a full disk only surfaces here.
        file.flush()
            .await
            .map_err(|e| format!("기록 쓰기 실패: {e}"))?;
        Ok(path)
    }
}

pub fn normalize_file_format(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "txt" | "text" => "txt",
        "csv" => "csv",
        _ => "md",
    }
}

pub fn sanitize_filename_part(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.trim().chars() {
        match ch {
            '/' | '\\' | ':' => out.push('-'),
            '*' | '?' | '"' | '<' | '>' | '|' => {}
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.trim_matches([' ', '.']).to_owned()
}

/// Formats `now` using either `strftime` directives (`%Y-%m-%d_%H-%M-%S`) or user-friendly tokens
/// (`YYYY-MM-DD_HH-mm-ss`, `YYYY-MM-DD_HH-MM-SS`, `YYYYMMDD_HHmmss`, etc.). Never panics.
pub fn format_datetime_pattern(now: DateTime<Local>, raw_pattern: &str) -> String {
    let pat = raw_pattern.trim();
    if pat.is_empty() {
        return String::new();
    }

    let formatted = if pat.contains('%') {
        let mut buf = String::new();
        if write!(&mut buf, "{}", now.format(pat)).is_ok() && !buf.trim().is_empty() {
            buf
        } else {
            now.format("%Y-%m-%d_%H-%M-%S").to_string()
        }
    } else {
        format_friendly_tokens(now, pat)
    };

    sanitize_filename_part(&formatted)
}

fn format_friendly_tokens(now: DateTime<Local>, pat: &str) -> String {
    let year4 = format!("{:04}", now.format("%Y").to_string().parse::<u32>().unwrap_or(2026));
    let year2 = format!("{:02}", now.format("%y").to_string().parse::<u32>().unwrap_or(26));
    let month = now.format("%m").to_string();
    let day = now.format("%d").to_string();
    let hour = format!("{:02}", now.hour());
    let min = format!("{:02}", now.minute());
    let sec = format!("{:02}", now.second());

    let has_lower_mm = pat.contains("mm");
    let bytes = pat.as_bytes();
    let mut i = 0usize;
    let mut seen_hour = false;
    let mut seen_month = false;
    let mut out = String::with_capacity(pat.len() + 8);

    while i < bytes.len() {
        let rest = &pat[i..];
        if rest.starts_with("YYYY") || rest.starts_with("yyyy") {
            out.push_str(&year4);
            i += 4;
        } else if rest.starts_with("YY") || rest.starts_with("yy") {
            out.push_str(&year2);
            i += 2;
        } else if rest.starts_with("DD") || rest.starts_with("dd") {
            out.push_str(&day);
            i += 2;
        } else if rest.starts_with("HH") || rest.starts_with("hh") {
            out.push_str(&hour);
            seen_hour = true;
            i += 2;
        } else if rest.starts_with("mm") {
            out.push_str(&min);
            i += 2;
        } else if rest.starts_with("MM") {
            // If user wrote e.g. "YYYY-MM-DD_HH-MM-SS" (uppercase MM for both month and minute),
            // treat MM after HH (or second MM when no lowercase `mm` exists) as minutes!
            if !has_lower_mm && (seen_hour || seen_month) {
                out.push_str(&min);
            } else {
                out.push_str(&month);
                seen_month = true;
            }
            i += 2;
        } else if rest.starts_with("SS") || rest.starts_with("ss") {
            out.push_str(&sec);
            i += 2;
        } else {
            let ch = rest.chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

pub fn build_record_filename(
    prefix: &str,
    datetime_format: &str,
    file_format: &str,
    now: DateTime<Local>,
) -> String {
    let ext = normalize_file_format(file_format);
    let clean_prefix = sanitize_filename_part(prefix);
    let clean_dt = format_datetime_pattern(now, datetime_format);

    let stem = match (clean_prefix.is_empty(), clean_dt.is_empty()) {
        (false, false) => format!("{clean_prefix}_{clean_dt}"),
        (false, true) => clean_prefix,
        (true, false) => clean_dt,
        (true, true) => format!("Scripter_{}", now.format("%Y-%m-%d_%H-%M-%S")),
    };
    format!("{stem}.{ext}")
}

fn build_header(opts: &RecordOptions<'_>, fmt: &str, now: DateTime<Local>) -> String {
    let ts_full = now.format("%Y-%m-%d %H:%M:%S");
    let mode_desc = if opts.primary_is_translation {
        if opts.include_secondary {
            "원문 + 번역"
        } else {
            "번역문만"
        }
    } else if opts.include_secondary {
        "포함"
    } else {
        "원문만"
    };

    match fmt {
        "csv" => "\u{FEFF}timestamp,source,translation\n".to_owned(),
        "txt" => format!(
            "=== {} ({ts_full}) | {}: {} | {} ===\n\n",
            opts.kind_title, opts.lang_label, opts.lang_value, mode_desc,
        ),
        _ => format!(
            "# {} ({ts_full})\n\n- **{}:** {}\n- **기록 내용:** {}\n\n---\n\n",
            opts.kind_title, opts.lang_label, opts.lang_value, mode_desc,
        ),
    }
}

fn build_entry(
    opts: &RecordOptions<'_>,
    fmt: &str,
    now: DateTime<Local>,
    src: &str,
    dst: Option<&str>,
) -> String {
    let src_clean = src.trim();
    let dst_clean = dst.map(str::trim).unwrap_or("");

    let (save_src, save_dst) = if opts.primary_is_translation {
        (
            if opts.include_secondary { src_clean } else { "" },
            dst_clean,
        )
    } else {
        (
            src_clean,
            if opts.include_secondary { dst_clean } else { "" },
        )
    };

    match fmt {
        "csv" => {
            let ts = now.format("%Y-%m-%d %H:%M:%S");
            format!(
                "{},{},{}\n",
                csv_escape(&ts.to_string()),
                csv_escape(save_src),
                csv_escape(save_dst),
            )
        }
        "txt" => {
            let ts = now.format("%H:%M:%S");
            match (!save_src.is_empty(), !save_dst.is_empty()) {
                (true, true) => format!("[{ts}] {save_src}\n           {save_dst}\n\n"),
                (true, false) => format!("[{ts}] {save_src}\n\n"),
                (false, true) => format!("[{ts}] {save_dst}\n\n"),
                (false, false) => String::new(),
            }
        }
        _ => {
            let ts = now.format("%H:%M:%S");
            match (!save_src.is_empty(), !save_dst.is_empty()) {
                (true, true) => format!(
                    "**[{ts}]**\n{}\n>\n{}\n\n",
                    md_quote(save_src),
                    md_quote(save_dst)
                ),
                (true, false) => format!("**[{ts}]** {save_src}\n\n"),
                (false, true) => format!("**[{ts}]** {save_dst}\n\n"),
                (false, false) => String::new(),
            }
        }
    }
}

/// Quotes every line, so multi-line OCR text stays inside the blockquote.
fn md_quote(text: &str) -> String {
    text.lines()
        .map(|line| format!("> {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn csv_escape(field: &str) -> String {
    let single_line = field.replace(['\r', '\n'], " ");
    // Recorded text comes from whatever is on screen: a leading formula character would make
    // Excel / Numbers execute the cell, so it is forced to plain text.
    let guard = if single_line.starts_with(['=', '+', '-', '@', '\t']) { "'" } else { "" };
    format!("\"{guard}{}\"", single_line.replace('"', "\"\""))
}

pub fn expand_dir(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return default_downloads_dir();
    }
    if let Some(rest) = trimmed.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    if trimmed == "~"
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home);
    }
    PathBuf::from(trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn builds_filenames_for_friendly_and_strftime_patterns() {
        let dt = Local.with_ymd_and_hms(2026, 12, 29, 15, 37, 18).unwrap();
        assert_eq!(
            build_record_filename("Scripter", "YYYY-MM-DD_HH-mm-ss", "md", dt),
            "Scripter_2026-12-29_15-37-18.md"
        );
        assert_eq!(
            build_record_filename("Meeting", "YYYY-MM-DD_HH-MM-SS", "txt", dt),
            "Meeting_2026-12-29_15-37-18.txt"
        );
        assert_eq!(
            build_record_filename("Scripter_OCR", "%Y%m%d_%H%M", "csv", dt),
            "Scripter_OCR_20261229_1537.csv"
        );
        // Sanitizes unsafe path characters and invalid strftime specs without panicking
        assert_eq!(
            build_record_filename("my/log:1*", "YYYY/MM/DD", "md", dt),
            "my-log-1_2026-12-29.md"
        );
        let fallback = build_record_filename("Safe", "%Q_invalid", "txt", dt);
        assert!(fallback.starts_with("Safe_") && fallback.ends_with(".txt"));
    }

    fn opts<'a>(dir: &'a str, file_format: &'a str) -> RecordOptions<'a> {
        RecordOptions {
            kind_title: "Test",
            lang_label: "lang",
            lang_value: "auto",
            dir,
            prefix: "log",
            datetime_format: "YYYY",
            file_format,
            include_secondary: true,
            primary_is_translation: true,
        }
    }

    #[tokio::test]
    async fn reopened_csv_keeps_a_single_header() {
        let dir = std::env::temp_dir().join(format!("scripter_csv_test_{}", std::process::id()));
        let dir_str = dir.to_string_lossy().into_owned();
        let mut path = PathBuf::new();
        for _ in 0..2 {
            let mut writer = TranscriptWriter::default();
            path = writer
                .append(&opts(&dir_str, "csv"), "src", Some("dst"))
                .await
                .unwrap();
        }
        let body = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(body.matches("timestamp,source,translation").count(), 1);
        assert_eq!(body.lines().count(), 3);
    }

    #[tokio::test]
    async fn format_change_and_deleted_folder_open_a_fresh_file() {
        let dir = std::env::temp_dir().join(format!("scripter_fmt_test_{}", std::process::id()));
        let dir_str = dir.to_string_lossy().into_owned();
        let mut writer = TranscriptWriter::default();
        let md = writer.append(&opts(&dir_str, "md"), "a", Some("b")).await.unwrap();
        let csv = writer.append(&opts(&dir_str, "csv"), "a", Some("b")).await.unwrap();
        assert_eq!(md.extension().unwrap(), "md");
        assert_eq!(csv.extension().unwrap(), "csv");

        std::fs::remove_dir_all(&dir).unwrap();
        writer.append(&opts(&dir_str, "csv"), "c", Some("d")).await.unwrap();
        let body = std::fs::read_to_string(&csv).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(body.contains("timestamp,source,translation") && body.contains("\"c\",\"d\""));
    }

    #[test]
    fn markdown_quotes_every_line_of_multiline_text() {
        let now = Local.with_ymd_and_hms(2026, 12, 29, 15, 37, 18).unwrap();
        assert_eq!(
            build_entry(&opts("", "md"), "md", now, "a\nb", Some("c")),
            "**[15:37:18]**\n> a\n> b\n>\n> c\n\n"
        );
    }

    #[test]
    fn escapes_csv_fields_cleanly() {
        assert_eq!(csv_escape("Hello, \"world\"\nnext"), "\"Hello, \"\"world\"\" next\"");
        assert_eq!(csv_escape("=HYPERLINK(1)"), "\"'=HYPERLINK(1)\"");
    }
}
