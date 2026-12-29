//! Markdown transcript logger (`Scripter_YYYY-MM-DD_HH-MM-SS.md`).

use std::path::PathBuf;

use tokio::io::AsyncWriteExt;

use crate::prefs::default_downloads_dir;

#[derive(Default)]
pub struct TranscriptWriter {
    file_path: Option<PathBuf>,
    initialized: bool,
}

impl TranscriptWriter {
    pub fn reset(&mut self) {
        self.file_path = None;
        self.initialized = false;
    }

    pub async fn append(
        &mut self,
        record_dir: &str,
        stt_lang: &str,
        record_translation: bool,
        src: &str,
        dst: Option<&str>,
    ) -> Result<PathBuf, String> {
        if self.file_path.is_none() {
            let dir = expand_dir(record_dir);
            tokio::fs::create_dir_all(&dir)
                .await
                .map_err(|e| format!("녹취록 폴더 생성 실패 ({}): {e}", dir.display()))?;
            let now = chrono::Local::now();
            let filename = format!("Scripter_{}.md", now.format("%Y-%m-%d_%H-%M-%S"));
            self.file_path = Some(dir.join(filename));
            self.initialized = false;
        }

        let path = self.file_path.clone().expect("file_path initialized");
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .await
            .map_err(|e| format!("녹취록 파일 열기 실패 ({}): {e}", path.display()))?;

        let now = chrono::Local::now();
        if !self.initialized {
            let header = format!(
                "# Scripter 녹취록 ({})\n\n- **음성인식 언어:** {}\n- **번역 기록:** {}\n\n---\n\n",
                now.format("%Y-%m-%d %H:%M:%S"),
                stt_lang,
                if record_translation { "포함" } else { "원문만" },
            );
            file.write_all(header.as_bytes())
                .await
                .map_err(|e| format!("녹취록 쓰기 실패: {e}"))?;
            self.initialized = true;
        }

        let ts = now.format("%H:%M:%S");
        let entry = if record_translation
            && let Some(t) = dst
            && !t.trim().is_empty()
        {
            format!("**[{ts}]**\n> {src}\n> {}\n\n", t.trim())
        } else {
            format!("**[{ts}]** {src}\n\n")
        };

        file.write_all(entry.as_bytes())
            .await
            .map_err(|e| format!("녹취록 쓰기 실패: {e}"))?;
        let _ = file.flush().await;
        Ok(path)
    }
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
