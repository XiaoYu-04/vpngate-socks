//! Bounded per-tunnel log ring and background file pump.

use std::collections::VecDeque;
use std::io::SeekFrom;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::task::JoinHandle;

pub(crate) const LOG_CAPACITY: usize = 500;
const MAX_LINE_CHARS: usize = 4096;
const MAX_PARTIAL_BYTES: usize = 16 * 1024;
const READ_CHUNK: u64 = 64 * 1024;

pub(crate) struct LogRing {
    capacity: usize,
    lines: Mutex<VecDeque<String>>,
}

impl LogRing {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            lines: Mutex::new(VecDeque::with_capacity(capacity)),
        }
    }

    pub(crate) fn push(&self, line: impl Into<String>) {
        let mut line = line.into();
        line.truncate(
            line.char_indices()
                .nth(MAX_LINE_CHARS)
                .map_or(line.len(), |(index, _)| index),
        );
        let line = line.trim_end_matches(['\r', '\n']).to_owned();
        if line.is_empty() {
            return;
        }
        let mut lines = self.lock();
        while lines.len() >= self.capacity {
            lines.pop_front();
        }
        lines.push_back(line);
    }

    pub(crate) fn snapshot(&self, limit: usize) -> Vec<String> {
        let lines = self.lock();
        let take = limit.min(lines.len());
        lines.iter().skip(lines.len() - take).cloned().collect()
    }

    fn lock(&self) -> MutexGuard<'_, VecDeque<String>> {
        self.lines
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

struct Pump {
    tag: &'static str,
    path: PathBuf,
    offset: u64,
    partial: String,
}

impl Pump {
    async fn drain(&mut self, ring: &LogRing) {
        let Ok(metadata) = tokio::fs::metadata(&self.path).await else {
            return;
        };
        let size = metadata.len();
        if size < self.offset {
            self.offset = 0;
            self.partial.clear();
        }
        if size == self.offset {
            return;
        }

        let Ok(mut file) = tokio::fs::File::open(&self.path).await else {
            return;
        };
        if file.seek(SeekFrom::Start(self.offset)).await.is_err() {
            return;
        }
        let limit = (size - self.offset).min(READ_CHUNK);
        let mut data = Vec::with_capacity(limit as usize);
        let Ok(read) = file.take(limit).read_to_end(&mut data).await else {
            return;
        };
        if read == 0 {
            return;
        }
        self.offset += read as u64;
        self.partial.push_str(&String::from_utf8_lossy(&data));
        while let Some(index) = self.partial.find('\n') {
            let line: String = self.partial.drain(..=index).collect();
            ring.push(format!("{}: {}", self.tag, line));
        }
        if self.partial.len() > MAX_PARTIAL_BYTES {
            let line = self.partial.clone();
            self.partial.clear();
            ring.push(format!("{}: {}", self.tag, line));
        }
    }
}

pub(crate) fn spawn_log_pump(
    sources: Vec<(&'static str, PathBuf)>,
    ring: Arc<LogRing>,
) -> JoinHandle<()> {
    let mut pumps: Vec<Pump> = sources
        .into_iter()
        .map(|(tag, path)| Pump {
            tag,
            path,
            offset: 0,
            partial: String::new(),
        })
        .collect();

    tokio::spawn(async move {
        loop {
            for pump in &mut pumps {
                pump.drain(&ring).await;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_only_the_tail() {
        let ring = LogRing::new(3);
        for line in ["1", "2", "3", "4", "5"] {
            ring.push(line);
        }
        assert_eq!(ring.snapshot(10), ["3", "4", "5"]);
        assert_eq!(ring.snapshot(1), ["5"]);
    }

    #[test]
    fn ignores_blank_lines_and_trims_crlf() {
        let ring = LogRing::new(4);
        ring.push("");
        ring.push("line\r\n");
        assert_eq!(ring.snapshot(4), ["line"]);
    }
}
