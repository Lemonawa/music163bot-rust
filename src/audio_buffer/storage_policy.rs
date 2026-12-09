use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use std::time::Instant as StdInstant;

use anyhow::{Context, Result};
use sysinfo::System;
use tokio::fs::File;
use uuid::Uuid;

use super::AudioBuffer;
use crate::config::{Config, StorageMode};

/// Cached System instance with last-refresh timestamp for throttling.
static SYSTEM: LazyLock<Mutex<(Option<System>, StdInstant)>> = LazyLock::new(|| {
    let mut sys = System::new().ok();
    if let Some(sys) = sys.as_mut() {
        sys.refresh_memory();
    }
    Mutex::new((sys, StdInstant::now()))
});

/// Minimum interval between memory refreshes (500ms).
const MEMORY_REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

impl AudioBuffer {
    /// Create a new audio buffer based on configuration and file characteristics.
    ///
    /// # Errors
    /// Returns an error if creating the disk file fails.
    pub async fn new(
        config: &Config,
        content_length: u64,
        filename: String,
        cache_dir: &str,
    ) -> Result<Self> {
        if Self::should_use_memory(config, content_length) {
            let capacity = usize::try_from(content_length).unwrap_or(usize::MAX);

            tracing::debug!(
                "AudioBuffer: using memory mode (capacity: {} bytes)",
                capacity
            );

            Ok(Self::Memory {
                data: Vec::with_capacity(capacity),
                filename,
            })
        } else {
            // The display name (sent to Telegram) intentionally omits the music_id, so two
            // distinct tracks that sanitize to the same "artist - title.ext" would otherwise
            // race on the same on-disk path (singleflight only dedupes by music_id). Give the
            // on-disk file a unique name while keeping the display filename clean.
            let disk_filename = Self::unique_disk_filename(&filename);
            Self::create_disk_buffer(filename, disk_filename, cache_dir, "using disk mode").await
        }
    }

    /// Build a collision-free on-disk filename from a display filename.
    fn unique_disk_filename(display_filename: &str) -> String {
        format!("{}_{display_filename}", Uuid::new_v4().simple())
    }

    /// Force creation of a disk-based buffer (for fallback scenarios).
    ///
    /// # Errors
    /// Returns an error if creating the disk file fails.
    pub async fn new_disk(filename: String, cache_dir: &str) -> Result<Self> {
        let disk_filename = filename.clone();
        Self::create_disk_buffer(filename, disk_filename, cache_dir, "forced disk mode").await
    }

    async fn create_disk_buffer(
        display_filename: String,
        disk_filename: String,
        cache_dir: &str,
        mode_label: &str,
    ) -> Result<Self> {
        super::ensure_safe_cache_filename(&disk_filename)?;
        let file_path = PathBuf::from(cache_dir).join(&disk_filename);

        tracing::debug!(
            "AudioBuffer: {} (path: {})",
            mode_label,
            file_path.display()
        );

        let file = File::create(&file_path)
            .await
            .with_context(|| format!("Failed to create file: {}", file_path.display()))?;

        Ok(Self::Disk {
            path: file_path,
            file: Some(file),
            filename: display_filename,
            written_bytes: 0,
        })
    }

    /// Determine if memory mode should be used based on configuration and system memory.
    fn should_use_memory(config: &Config, content_length: u64) -> bool {
        if config.storage.storage_mode == StorageMode::Disk || content_length == 0 {
            return false;
        }

        let max_bytes = config
            .storage
            .memory_max_file_mb
            .saturating_mul(1024 * 1024);
        if content_length > max_bytes {
            return false;
        }

        if config.storage.storage_mode == StorageMode::Hybrid {
            let threshold_bytes = config
                .storage
                .memory_threshold_mb
                .saturating_mul(1024 * 1024);
            if content_length > threshold_bytes {
                return false;
            }
        }

        let file_size_mb = content_length.div_ceil(1024 * 1024);
        let available_mb = Self::get_available_memory_mb();
        let required_mb = file_size_mb.saturating_add(config.storage.memory_buffer_mb);
        available_mb >= required_mb
    }

    /// Get available system memory in MB (throttled to avoid frequent syscalls).
    pub fn get_available_memory_mb() -> u64 {
        let Ok(mut guard) = SYSTEM.lock() else {
            return 0;
        };
        let (system, last_refresh) = &mut *guard;
        let Some(sys) = system.as_mut() else {
            return 0;
        };
        if last_refresh.elapsed() >= MEMORY_REFRESH_INTERVAL {
            sys.refresh_memory();
            *last_refresh = StdInstant::now();
        }
        sys.available_memory() / (1024 * 1024)
    }
}
