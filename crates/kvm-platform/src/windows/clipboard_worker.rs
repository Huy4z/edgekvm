//! Windows 剪贴板专用线程的状态与事件处理（**零 `unsafe`**）。
//!
//! `ClipThreadState` 只由专用线程栈帧独占；本模块通过 `clipboard_win32` 暴露的安全包装函数
//! 执行阻塞式读写，自身不含任何 `unsafe`；停止后直接拒绝所有未开始请求。

use std::sync::Arc;
use std::sync::atomic::Ordering;

use tokio::sync::mpsc::Receiver;
use windows_sys::Win32::Foundation::HWND;

use super::clipboard_client::ClipboardShared;
use super::clipboard_logic::{ClipboardFilter, ClipboardObservation, LatestEventSender, RetryPolicy};
use super::clipboard_win32::{
    ClipboardRequest, clipboard_sequence_number, open_clipboard, read_contents_locked, write_contents_locked,
};
use crate::{ClipboardChange, PlatformError};

pub(super) struct ClipThreadState {
    pub(super) hwnd: HWND,
    pub(super) self_format: u32,
    pub(super) filter: ClipboardFilter,
    pub(super) events_tx: LatestEventSender<Result<ClipboardChange, PlatformError>>,
    pub(super) requests_rx: Receiver<ClipboardRequest>,
    pub(super) retry: RetryPolicy,
    pub(super) shared: Arc<ClipboardShared>,
}

/// 窗口过程只记录通知：不访问状态、不创建任何 `&mut` 引用。
pub(super) fn notify_clipboard_update(shared: &ClipboardShared) {
    shared.woken.store(true, Ordering::SeqCst);
}

pub(super) fn handle_clipboard_update(state: &mut ClipThreadState) {
    if state.shared.stop_requested.load(Ordering::SeqCst) {
        return;
    }
    let sequence = clipboard_sequence_number();
    let Some(_lock) = open_clipboard(state.hwnd, &state.retry) else {
        tracing::debug!("OpenClipboard failed after bounded retries; dropping update");
        return;
    };
    let max_bytes = state.shared.max_bytes.load(Ordering::SeqCst);
    let (text, has_marker) = match read_contents_locked(state.self_format, max_bytes) {
        Ok(result) => result,
        Err(PlatformError::ClipboardTooLarge { byte_len, max_bytes }) => {
            tracing::debug!(byte_len, max_bytes, "clipboard text exceeds limit; reporting ClipboardTooLarge");
            state.events_tx.publish(Err(PlatformError::ClipboardTooLarge { byte_len, max_bytes }));
            return;
        }
        Err(err) => {
            tracing::debug!(error = %err, "clipboard read failed while handling update");
            return;
        }
    };
    let Some(text) = text else {
        return;
    };
    let observation = state.filter.observe(sequence, has_marker, &text);
    if let ClipboardObservation::External { text, sequence } = observation {
        state.events_tx.publish(Ok(ClipboardChange { text, sequence }));
    }
}

pub(super) fn reject_request_closed(request: ClipboardRequest) {
    match request {
        ClipboardRequest::Read { reply } => {
            let _ = reply.send(Err(PlatformError::Closed));
        }
        ClipboardRequest::Write { reply, .. } => {
            let _ = reply.send(Err(PlatformError::Closed));
        }
    }
}

pub(super) fn handle_clipboard_request(state: &mut ClipThreadState, request: ClipboardRequest) {
    if state.shared.stop_requested.load(Ordering::SeqCst) {
        reject_request_closed(request);
        return;
    }
    let max_bytes = state.shared.max_bytes.load(Ordering::SeqCst);
    match request {
        ClipboardRequest::Read { reply } => {
            let result = match open_clipboard(state.hwnd, &state.retry) {
                None => {
                    Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "OpenClipboard failed after bounded retries")
                        .into())
                }
                Some(_lock) => read_contents_locked(state.self_format, max_bytes).map(|(text, _)| text),
            };
            let _ = reply.send(result);
        }
        ClipboardRequest::Write { text, reply } => {
            let result = match open_clipboard(state.hwnd, &state.retry) {
                None => {
                    Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "OpenClipboard failed after bounded retries")
                        .into())
                }
                Some(_lock) => write_contents_locked(state.self_format, &text, max_bytes).inspect(|()| {
                    state.filter.note_self_write(&text);
                }),
            };
            let _ = reply.send(result);
        }
    }
}
