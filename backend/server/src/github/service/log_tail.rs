//! Build log tails attached to failed check runs.

use std::io::SeekFrom;
use std::path::Path;

use tokio::io::{AsyncReadExt, AsyncSeekExt};

use super::GitHubService;
use crate::db::model::DrvId;

/// Bytes read from the end of a log. Check-run summaries are capped at
/// 64 KiB by GitHub, so a tail never needs more than this.
const MAX_TAIL_BYTES: u64 = 64 * 1024;

impl GitHubService {
    /// Last `lines` lines of the drv's build log, or `None` if the log is
    /// missing or empty.
    pub(super) async fn fetch_log_tail(&self, drv_id: &DrvId, lines: usize) -> Option<String> {
        let path = self.logs_dir.join(drv_id.drv_hash()).join("build.log");
        read_log_tail(&path, lines).await
    }
}

/// Read the last `lines` lines of `path`, looking at no more than
/// `MAX_TAIL_BYTES` from the end so huge logs are not loaded whole.
async fn read_log_tail(path: &Path, lines: usize) -> Option<String> {
    let mut file = tokio::fs::File::open(path).await.ok()?;
    let len = file.metadata().await.ok()?.len();
    let start = len.saturating_sub(MAX_TAIL_BYTES);
    file.seek(SeekFrom::Start(start)).await.ok()?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).await.ok()?;

    let text = String::from_utf8_lossy(&buf);
    let mut all: Vec<&str> = text.lines().collect();
    if start > 0 && !all.is_empty() {
        // The first line was cut by the seek.
        all.remove(0);
    }
    if all.is_empty() {
        return None;
    }
    let first = all.len().saturating_sub(lines);
    Some(all[first..].join("\n"))
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    fn log_file(content: &str) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(content.as_bytes()).unwrap();
        file
    }

    #[tokio::test]
    async fn returns_last_lines() {
        let file = log_file("a\nb\nc\nd\n");
        assert_eq!(read_log_tail(file.path(), 2).await.as_deref(), Some("c\nd"));
        assert_eq!(
            read_log_tail(file.path(), 10).await.as_deref(),
            Some("a\nb\nc\nd")
        );
    }

    #[tokio::test]
    async fn missing_or_empty_log_is_none() {
        assert_eq!(
            read_log_tail(Path::new("/nonexistent/build.log"), 5).await,
            None
        );
        let file = log_file("");
        assert_eq!(read_log_tail(file.path(), 5).await, None);
    }

    #[tokio::test]
    async fn large_log_drops_partial_first_line() {
        let line = "x".repeat(1000);
        let mut content = String::new();
        for i in 0..200 {
            content.push_str(&format!("{i} {line}\n"));
        }
        let file = log_file(&content);
        let tail = read_log_tail(file.path(), 1000).await.unwrap();
        assert!(tail.ends_with(&format!("199 {line}")));
        // Every returned line is whole.
        assert!(tail.lines().all(|l| l.len() > line.len()));
        assert!((tail.len() as u64) <= MAX_TAIL_BYTES);
    }
}
