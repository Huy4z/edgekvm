//! 常驻 `RemoteDesktop` 会话上的全天候纯文本剪贴板（`org.freedesktop.portal.Clipboard`）。

use std::collections::HashMap;
use std::os::fd::OwnedFd as StdOwnedFd;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, warn};
use zbus::OwnedObjectPath;

use super::clipboard_logic::{
    ClipboardLogic, ClipboardLogicError, DEFAULT_MAX_CLIPBOARD_BYTES, OwnerChangeDecision, TEXT_MIME_FALLBACK,
    TEXT_MIME_PRIMARY, TransferDecision,
};
use super::portal::{IFACE_CLIPBOARD, PORTAL_DEST, PORTAL_PATH};
use super::session::RemoteDesktopSession;
use crate::{ClipboardChange, PlatformError, TextClipboard};

const IO_TIMEOUT: Duration = Duration::from_secs(2);
const CHANGE_QUEUE: usize = 128;

/// Wayland 门户纯文本剪贴板实现。
pub struct WaylandClipboard {
    session: Arc<RemoteDesktopSession>,
    shared: Arc<Mutex<ClipboardLogic>>,
    change_rx: mpsc::Receiver<Result<ClipboardChange, PlatformError>>,
    task: JoinHandle<()>,
}

impl WaylandClipboard {
    /// 挂接在常驻 RemoteDesktop 会话上；要求会话已授予 `clipboard_enabled`。
    pub async fn open(session: Arc<RemoteDesktopSession>, max_bytes: usize) -> Result<Self, PlatformError> {
        if !session.clipboard_enabled() {
            return Err(PlatformError::Unavailable("RemoteDesktop session did not grant clipboard access".into()));
        }
        let signals = session.client().subscribe_signals(PORTAL_DEST, PORTAL_PATH, IFACE_CLIPBOARD, None).await?;
        let max_bytes = if max_bytes == 0 { DEFAULT_MAX_CLIPBOARD_BYTES } else { max_bytes };
        let shared = Arc::new(Mutex::new(ClipboardLogic::new(max_bytes)));
        let (change_tx, change_rx) = mpsc::channel(CHANGE_QUEUE);
        let task = tokio::spawn(run_clipboard_task(session.clone(), shared.clone(), signals, change_tx));
        Ok(Self { session, shared, change_rx, task })
    }
}

impl Drop for WaylandClipboard {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl TextClipboard for WaylandClipboard {
    async fn read_text(&self) -> Result<Option<String>, PlatformError> {
        Ok(self.shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).current_text().map(str::to_owned))
    }

    async fn write_text(&mut self, text: &str) -> Result<(), PlatformError> {
        {
            let mut logic = self.shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            logic.record_self_write(text).map_err(clipboard_logic_to_platform)?;
        }
        self.session.set_selection_text(&[TEXT_MIME_PRIMARY, TEXT_MIME_FALLBACK]).await
    }

    async fn next_change(&mut self) -> Result<ClipboardChange, PlatformError> {
        self.change_rx.recv().await.unwrap_or(Err(PlatformError::Closed))
    }

    fn set_max_bytes(&mut self, max_bytes: usize) {
        self.shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).set_max_bytes(max_bytes);
    }

    fn max_bytes_updater(&self) -> Option<Arc<dyn Fn(usize) + Send + Sync>> {
        let shared = self.shared.clone();
        Some(Arc::new(move |max_bytes| {
            shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).set_max_bytes(max_bytes);
        }))
    }
}

async fn run_clipboard_task(
    session: Arc<RemoteDesktopSession>,
    shared: Arc<Mutex<ClipboardLogic>>,
    mut signals: zbus::MessageStream,
    change_tx: mpsc::Sender<Result<ClipboardChange, PlatformError>>,
) {
    while let Some(next) = signals.next().await {
        let msg = match next {
            Ok(msg) => msg,
            Err(err) => {
                warn!(error = %err, "clipboard signal stream error");
                break;
            }
        };
        let member = match msg.header().member() {
            Some(member) => member.as_str().to_owned(),
            None => continue,
        };
        match member.as_str() {
            "SelectionOwnerChanged" => {
                let body: Result<(OwnedObjectPath, HashMap<String, zbus::OwnedVariant>), _> = msg.body().deserialize();
                let Ok((session_path, options)) = body else { continue };
                if session_path.as_str() != session.session_handle() {
                    continue;
                }
                let is_owner = super::portal::get_bool(&options, "session_is_owner").unwrap_or(false);
                let mime_types = super::portal::get_str_list(&options, "mime_types").unwrap_or_default();
                let (decision, max_bytes) = {
                    let mut logic = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    (logic.owner_changed(is_owner, &mime_types), logic.max_bytes())
                };
                match decision {
                    OwnerChangeDecision::IgnoreSelfWrite | OwnerChangeDecision::IgnoreNonText => {}
                    OwnerChangeDecision::Read { preferred_mime } => {
                        match read_selection_text(&session, preferred_mime, max_bytes).await {
                            Ok(Some(text)) => {
                                let accepted = shared
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .accept_external_text(text);
                                match accepted {
                                    Ok(Some(change)) => {
                                        if let Err(tokio::sync::mpsc::error::TrySendError::Full(Ok(change))) =
                                            change_tx.try_send(Ok(change))
                                        {
                                            debug!(sequence = change.sequence, "clipboard change queue full; dropping");
                                        }
                                    }
                                    Ok(None) => {}
                                    Err(ClipboardLogicError::TooLarge { bytes, max }) => {
                                        let _ = change_tx.try_send(Err(PlatformError::ClipboardTooLarge {
                                            byte_len: bytes,
                                            max_bytes: max,
                                        }));
                                    }
                                }
                            }
                            Ok(None) => {}
                            Err(err @ PlatformError::ClipboardTooLarge { .. }) => {
                                let _ = change_tx.try_send(Err(err));
                            }
                            Err(err) => debug!(error = %err, "clipboard selection read failed"),
                        }
                    }
                }
            }
            "SelectionTransfer" => {
                let body: Result<(OwnedObjectPath, String, u32), _> = msg.body().deserialize();
                let Ok((session_path, mime, serial)) = body else { continue };
                if session_path.as_str() != session.session_handle() {
                    continue;
                }
                let (decision, text) = {
                    let logic = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    (logic.transfer_request(&mime), logic.current_text().map(str::to_owned))
                };
                if !matches!(decision, TransferDecision::Serve { .. }) {
                    continue;
                }
                let Some(text) = text else { continue };
                let result = write_selection_transfer(&session, serial, text.as_bytes()).await;
                let success = result.is_ok();
                if let Err(err) = result {
                    warn!(error = %err, serial, "clipboard SelectionWrite failed");
                }
                if let Err(err) = session.selection_write_done(serial, success).await {
                    warn!(error = %err, serial, "clipboard SelectionWriteDone failed");
                }
            }
            _ => {}
        }
    }
}

async fn read_selection_text(
    session: &RemoteDesktopSession,
    mime: &str,
    max_bytes: usize,
) -> Result<Option<String>, PlatformError> {
    let fd = session.selection_read_fd(mime).await?;
    let bytes = read_fd_limited(fd, max_bytes).await?;
    Ok(decode_text_bytes(bytes))
}

async fn write_selection_transfer(
    session: &RemoteDesktopSession,
    serial: u32,
    data: &[u8],
) -> Result<(), PlatformError> {
    let fd = session.selection_write_fd(serial).await?;
    write_fd_all(fd, data).await
}

/// 从剪贴板文件描述符按流式硬上限读取字节，超限时立即截断并返回 [`PlatformError::ClipboardTooLarge`]。
pub async fn read_fd_limited(fd: StdOwnedFd, max_bytes: usize) -> Result<Vec<u8>, PlatformError> {
    let mut file = tokio::fs::File::from_std(std::fs::File::from(fd));
    let mut out = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let read = tokio::time::timeout(IO_TIMEOUT, file.read(&mut chunk))
            .await
            .map_err(|_| PlatformError::Timeout("clipboard read"))?
            .map_err(PlatformError::Io)?;
        if read == 0 {
            break;
        }
        if out.len() + read > max_bytes {
            return Err(PlatformError::ClipboardTooLarge { byte_len: out.len() + read, max_bytes });
        }
        out.extend_from_slice(&chunk[..read]);
    }
    Ok(out)
}

async fn write_fd_all(fd: StdOwnedFd, data: &[u8]) -> Result<(), PlatformError> {
    let mut file = tokio::fs::File::from_std(std::fs::File::from(fd));
    tokio::time::timeout(IO_TIMEOUT, async {
        file.write_all(data).await?;
        file.flush().await?;
        Ok::<(), std::io::Error>(())
    })
    .await
    .map_err(|_| PlatformError::Timeout("clipboard write"))?
    .map_err(PlatformError::Io)
}

/// 只接受严格合法的 UTF-8 文本，非法字节直接丢弃。
pub fn decode_text_bytes(bytes: Vec<u8>) -> Option<String> {
    String::from_utf8(bytes).ok()
}

fn clipboard_logic_to_platform(err: ClipboardLogicError) -> PlatformError {
    PlatformError::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, err.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_decoding_enforces_strict_utf8_text_only() {
        assert_eq!(decode_text_bytes("你好\n".as_bytes().to_vec()).as_deref(), Some("你好\n"));
        assert_eq!(decode_text_bytes(vec![0xff, 0xfe, 0xfd]), None);
        assert_eq!(decode_text_bytes(Vec::new()).as_deref(), Some(""));
    }

    #[tokio::test]
    async fn read_fd_limited_reports_clipboard_too_large_and_respects_limit() {
        use std::io::Write;
        use std::os::unix::net::UnixStream;

        let (mut writer, reader) = UnixStream::pair().unwrap();
        writer.write_all(&[b'x'; 64]).unwrap();
        drop(writer);

        let err = read_fd_limited(reader.into(), 32).await.unwrap_err();
        match err {
            PlatformError::ClipboardTooLarge { byte_len, max_bytes } => {
                assert!(byte_len > 32, "expected observed byte_len > 32, got {byte_len}");
                assert_eq!(max_bytes, 32);
            }
            other => panic!("expected PlatformError::ClipboardTooLarge, got {other:?}"),
        }
    }
}
