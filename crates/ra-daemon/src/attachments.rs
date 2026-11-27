use ra_proto::{MAX_ATTACHMENT_BYTES, MuxFrame, StreamOpenMeta, WireError, WireErrorCode};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use tokio::sync::{Mutex, Notify};
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct CompletedAttachment {
    pub remote_path: String,
    pub sha256: String,
    pub size_bytes: u64,
}

struct InFlightUpload {
    session_id: Uuid,
    attachment_id: Uuid,
    final_path: PathBuf,
    temp_path: PathBuf,
    file: File,
    hasher: Sha256,
    declared_size: u64,
    written: u64,
}

/// Manages bounded `<= 10 MiB` muxed attachment uploads into `0700` per-session directories.
pub struct AttachmentManager {
    base_dir: PathBuf,
    inflight: Mutex<HashMap<u32, InFlightUpload>>,
    completed: Mutex<HashMap<(Uuid, Uuid), Result<CompletedAttachment, WireError>>>,
    notify: Notify,
}

impl AttachmentManager {
    #[must_use]
    pub fn new(base_dir: PathBuf) -> Self {
        Self {
            base_dir,
            inflight: Mutex::new(HashMap::new()),
            completed: Mutex::new(HashMap::new()),
            notify: Notify::new(),
        }
    }

    /// Validate an attachment filename (strictly a single safe path segment).
    pub fn validate_filename(name: &str) -> Result<String, WireError> {
        let trimmed = name.trim();
        if trimmed.is_empty()
            || trimmed == "."
            || trimmed == ".."
            || trimmed.starts_with('.')
            || trimmed.contains('/')
            || trimmed.contains('\\')
            || trimmed.contains('\0')
            || trimmed.contains("..")
        {
            return Err(WireError::new(
                WireErrorCode::InvalidRequest,
                format!("unsafe attachment filename `{name}`"),
            ));
        }
        Ok(trimmed.to_string())
    }

    pub async fn handle_stream_open(&self, channel_id: u32, frame: &MuxFrame) {
        let Ok(StreamOpenMeta::AttachmentUpload {
            session_id,
            attachment_id,
            filename,
            mime_type: _,
            size_bytes,
        }) = frame.decode::<StreamOpenMeta>()
        else {
            return;
        };

        if size_bytes as usize > MAX_ATTACHMENT_BYTES {
            self.record_error(
                session_id,
                attachment_id,
                WireError::new(
                    WireErrorCode::InvalidRequest,
                    format!("attachment exceeds {MAX_ATTACHMENT_BYTES} byte limit"),
                ),
            )
            .await;
            return;
        }

        let clean_name = match Self::validate_filename(&filename) {
            Ok(n) => n,
            Err(err) => {
                self.record_error(session_id, attachment_id, err).await;
                return;
            }
        };

        let session_dir = self.base_dir.join(session_id.to_string());
        if let Err(err) = ra_config::ensure_private_dir(&session_dir) {
            self.record_error(
                session_id,
                attachment_id,
                WireError::new(WireErrorCode::Internal, err.to_string()),
            )
            .await;
            return;
        }

        let final_name = format!(
            "{}_{}",
            &attachment_id.simple().to_string()[..8],
            clean_name
        );
        let final_path = session_dir.join(final_name);
        let temp_path = session_dir.join(format!(".part-{}", attachment_id.simple()));

        match open_private_file(&temp_path) {
            Ok(file) => {
                self.inflight.lock().await.insert(
                    channel_id,
                    InFlightUpload {
                        session_id,
                        attachment_id,
                        final_path,
                        temp_path,
                        file,
                        hasher: Sha256::new(),
                        declared_size: size_bytes,
                        written: 0,
                    },
                );
            }
            Err(err) => {
                self.record_error(
                    session_id,
                    attachment_id,
                    WireError::new(WireErrorCode::Internal, err.to_string()),
                )
                .await;
            }
        }
    }

    pub async fn handle_stream_data(&self, channel_id: u32, payload: &[u8]) {
        let mut guard = self.inflight.lock().await;
        let Some(state) = guard.get_mut(&channel_id) else {
            return;
        };
        let next_total = state.written + payload.len() as u64;
        if next_total as usize > MAX_ATTACHMENT_BYTES || next_total > state.declared_size {
            let sid = state.session_id;
            let aid = state.attachment_id;
            let tmp = state.temp_path.clone();
            guard.remove(&channel_id);
            drop(guard);
            let _ = std::fs::remove_file(tmp);
            self.record_error(
                sid,
                aid,
                WireError::new(
                    WireErrorCode::InvalidRequest,
                    "attachment stream exceeded declared or maximum byte limit",
                ),
            )
            .await;
            return;
        }

        if let Err(err) = state.file.write_all(payload) {
            let sid = state.session_id;
            let aid = state.attachment_id;
            let tmp = state.temp_path.clone();
            guard.remove(&channel_id);
            drop(guard);
            let _ = std::fs::remove_file(tmp);
            self.record_error(
                sid,
                aid,
                WireError::new(WireErrorCode::Internal, err.to_string()),
            )
            .await;
            return;
        }
        state.hasher.update(payload);
        state.written = next_total;
    }

    pub async fn handle_stream_close(&self, channel_id: u32) {
        let Some(mut state) = self.inflight.lock().await.remove(&channel_id) else {
            return;
        };
        if state.written != state.declared_size {
            let _ = std::fs::remove_file(&state.temp_path);
            self.record_error(
                state.session_id,
                state.attachment_id,
                WireError::new(
                    WireErrorCode::InvalidRequest,
                    format!(
                        "attachment truncated: got {} bytes, expected {}",
                        state.written, state.declared_size
                    ),
                ),
            )
            .await;
            return;
        }

        if let Err(err) = state.file.flush() {
            let _ = std::fs::remove_file(&state.temp_path);
            self.record_error(
                state.session_id,
                state.attachment_id,
                WireError::new(WireErrorCode::Internal, err.to_string()),
            )
            .await;
            return;
        }
        drop(state.file);

        if let Err(err) = std::fs::rename(&state.temp_path, &state.final_path) {
            let _ = std::fs::remove_file(&state.temp_path);
            self.record_error(
                state.session_id,
                state.attachment_id,
                WireError::new(WireErrorCode::Internal, err.to_string()),
            )
            .await;
            return;
        }

        let digest = state.hasher.finalize();
        let sha256: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        let res = CompletedAttachment {
            remote_path: state.final_path.display().to_string(),
            sha256,
            size_bytes: state.written,
        };
        self.completed
            .lock()
            .await
            .insert((state.session_id, state.attachment_id), Ok(res));
        self.notify.notify_waiters();
    }

    pub async fn handle_stream_error(&self, channel_id: u32, reason: String) {
        if let Some(state) = self.inflight.lock().await.remove(&channel_id) {
            let _ = std::fs::remove_file(&state.temp_path);
            self.record_error(
                state.session_id,
                state.attachment_id,
                WireError::new(WireErrorCode::Internal, reason),
            )
            .await;
        }
    }

    /// Wait briefly for an uploaded stream to finish closing and return its staged metadata.
    pub async fn commit(
        &self,
        session_id: Uuid,
        attachment_id: Uuid,
    ) -> Result<CompletedAttachment, WireError> {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let notified = self.notify.notified();
            if let Some(res) = self
                .completed
                .lock()
                .await
                .remove(&(session_id, attachment_id))
            {
                return res;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(WireError::new(
                    WireErrorCode::NotFound,
                    format!("attachment {attachment_id} not staged or timed out"),
                ));
            }
            let _ = tokio::time::timeout(std::time::Duration::from_millis(200), notified).await;
        }
    }

    /// Check whether `remote_path` lies safely inside the session's attachment directory.
    #[must_use]
    pub fn is_session_attachment(&self, session_id: Uuid, remote_path: &Path) -> bool {
        let session_dir = self.base_dir.join(session_id.to_string());
        let canon_dir = std::fs::canonicalize(&session_dir).unwrap_or(session_dir);
        let canon_file = std::fs::canonicalize(remote_path).unwrap_or_else(|_| remote_path.into());
        canon_file.starts_with(canon_dir) && canon_file.is_file()
    }

    async fn record_error(&self, session_id: Uuid, attachment_id: Uuid, err: WireError) {
        self.completed
            .lock()
            .await
            .insert((session_id, attachment_id), Err(err));
        self.notify.notify_waiters();
    }
}

fn open_private_file(path: &Path) -> std::io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)
    }
}
