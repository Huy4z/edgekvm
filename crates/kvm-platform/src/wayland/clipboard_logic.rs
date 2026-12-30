//! 纯逻辑纯文本剪贴板状态：MIME 选择、本机写入标记与防回环判定。

use std::fmt;

use crate::ClipboardChange;

pub const TEXT_MIME_PRIMARY: &str = "text/plain;charset=utf-8";
pub const TEXT_MIME_FALLBACK: &str = "text/plain";
pub const DEFAULT_MAX_CLIPBOARD_BYTES: usize = 4 * 1024 * 1024;

/// 剪贴板逻辑错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardLogicError {
    TooLarge { bytes: usize, max: usize },
}

impl fmt::Display for ClipboardLogicError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { bytes, max } => {
                write!(f, "clipboard text is {bytes} bytes, exceeding limit {max}")
            }
        }
    }
}

impl std::error::Error for ClipboardLogicError {}

/// `SelectionOwnerChanged` 的处理决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerChangeDecision {
    IgnoreSelfWrite,
    IgnoreNonText,
    Read { preferred_mime: &'static str },
}

/// `SelectionTransfer` 的处理决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferDecision {
    Serve { mime: &'static str },
    Ignore,
}

/// 纯逻辑剪贴板状态机。
#[derive(Debug, Default)]
pub struct ClipboardLogic {
    current_text: Option<String>,
    self_owned: bool,
    sequence: u64,
    max_bytes: usize,
}

impl ClipboardLogic {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            current_text: None,
            self_owned: false,
            sequence: 0,
            max_bytes: if max_bytes == 0 { DEFAULT_MAX_CLIPBOARD_BYTES } else { max_bytes },
        }
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    pub fn set_max_bytes(&mut self, max_bytes: usize) {
        self.max_bytes = if max_bytes == 0 { DEFAULT_MAX_CLIPBOARD_BYTES } else { max_bytes };
    }

    pub fn current_text(&self) -> Option<&str> {
        self.current_text.as_deref()
    }

    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    pub fn is_self_owned(&self) -> bool {
        self.self_owned
    }

    pub fn record_self_write(&mut self, text: &str) -> Result<u64, ClipboardLogicError> {
        if text.len() > self.max_bytes {
            return Err(ClipboardLogicError::TooLarge { bytes: text.len(), max: self.max_bytes });
        }
        self.sequence = self.sequence.saturating_add(1);
        self.current_text = Some(text.to_owned());
        self.self_owned = true;
        Ok(self.sequence)
    }

    pub fn owner_changed(&mut self, session_is_owner: bool, mime_types: &[String]) -> OwnerChangeDecision {
        if session_is_owner {
            self.self_owned = true;
            return OwnerChangeDecision::IgnoreSelfWrite;
        }
        self.self_owned = false;
        if mime_types.iter().any(|m| m.eq_ignore_ascii_case(TEXT_MIME_PRIMARY)) {
            OwnerChangeDecision::Read { preferred_mime: TEXT_MIME_PRIMARY }
        } else if mime_types.iter().any(|m| m.eq_ignore_ascii_case(TEXT_MIME_FALLBACK)) {
            OwnerChangeDecision::Read { preferred_mime: TEXT_MIME_FALLBACK }
        } else {
            OwnerChangeDecision::IgnoreNonText
        }
    }

    pub fn accept_external_text(&mut self, text: String) -> Result<Option<ClipboardChange>, ClipboardLogicError> {
        if text.len() > self.max_bytes {
            return Err(ClipboardLogicError::TooLarge { bytes: text.len(), max: self.max_bytes });
        }
        self.self_owned = false;
        if text.is_empty() {
            self.current_text = None;
            return Ok(None);
        }
        self.sequence = self.sequence.saturating_add(1);
        self.current_text = Some(text.clone());
        Ok(Some(ClipboardChange { text, sequence: self.sequence }))
    }

    pub fn transfer_request(&self, mime: &str) -> TransferDecision {
        if !is_text_mime(mime) || self.current_text.as_deref().is_none_or(str::is_empty) {
            return TransferDecision::Ignore;
        }
        let mime = if mime.eq_ignore_ascii_case(TEXT_MIME_PRIMARY) { TEXT_MIME_PRIMARY } else { TEXT_MIME_FALLBACK };
        TransferDecision::Serve { mime }
    }
}

/// 判断 MIME 是否为受支持的纯文本类型。
pub fn is_text_mime(mime: &str) -> bool {
    mime.eq_ignore_ascii_case(TEXT_MIME_PRIMARY) || mime.eq_ignore_ascii_case(TEXT_MIME_FALLBACK)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mimes(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn self_write_is_marked_and_own_selection_echo_is_ignored() {
        let mut logic = ClipboardLogic::new(1024);
        let seq = logic.record_self_write("hello 世界").unwrap();
        assert_eq!(seq, 1);
        assert_eq!(logic.current_text(), Some("hello 世界"));
        assert!(logic.is_self_owned());

        assert_eq!(logic.owner_changed(true, &mimes(&[TEXT_MIME_PRIMARY])), OwnerChangeDecision::IgnoreSelfWrite);
        assert!(logic.is_self_owned());
        assert_eq!(logic.sequence(), 1);
    }

    #[test]
    fn external_owner_prefers_utf8_mime_then_plain_fallback() {
        let mut logic = ClipboardLogic::new(1024);
        logic.record_self_write("mine").unwrap();
        assert_eq!(
            logic.owner_changed(false, &mimes(&["text/html", TEXT_MIME_FALLBACK, TEXT_MIME_PRIMARY])),
            OwnerChangeDecision::Read { preferred_mime: TEXT_MIME_PRIMARY }
        );
        assert!(!logic.is_self_owned());
        assert_eq!(
            logic.owner_changed(false, &mimes(&[TEXT_MIME_FALLBACK])),
            OwnerChangeDecision::Read { preferred_mime: TEXT_MIME_FALLBACK }
        );
        assert_eq!(
            logic.owner_changed(false, &mimes(&["image/png", "application/vnd.portal.filetransfer"])),
            OwnerChangeDecision::IgnoreNonText
        );
        assert!(is_text_mime("TEXT/PLAIN;CHARSET=UTF-8"));
        assert!(!is_text_mime("text/rtf"));
    }

    #[test]
    fn external_text_emits_change_and_history_tool_rewrite_is_new_change() {
        let mut logic = ClipboardLogic::new(1024);
        logic.record_self_write("same").unwrap();
        assert_eq!(
            logic.accept_external_text("first".into()).unwrap(),
            Some(ClipboardChange { text: "first".into(), sequence: 2 })
        );
        assert_eq!(logic.current_text(), Some("first"));
        assert!(!logic.is_self_owned());

        logic.record_self_write("same").unwrap();
        let rewrite = logic.accept_external_text("same".into()).unwrap().unwrap();
        assert_eq!(rewrite.sequence, 4);
        assert_eq!(rewrite.text, "same");
        assert_eq!(
            logic.owner_changed(false, &mimes(&[TEXT_MIME_PRIMARY])),
            OwnerChangeDecision::Read { preferred_mime: TEXT_MIME_PRIMARY }
        );
    }

    #[test]
    fn transfer_request_serves_only_text_mime_with_content() {
        let mut logic = ClipboardLogic::new(1024);
        assert_eq!(logic.transfer_request(TEXT_MIME_PRIMARY), TransferDecision::Ignore);
        logic.record_self_write("payload").unwrap();
        assert_eq!(logic.transfer_request(TEXT_MIME_PRIMARY), TransferDecision::Serve { mime: TEXT_MIME_PRIMARY });
        assert_eq!(logic.transfer_request(TEXT_MIME_FALLBACK), TransferDecision::Serve { mime: TEXT_MIME_FALLBACK });
        assert_eq!(logic.transfer_request("image/png"), TransferDecision::Ignore);
    }

    #[test]
    fn oversized_text_is_rejected_and_empty_external_text_clears_content() {
        let mut logic = ClipboardLogic::new(4);
        assert_eq!(logic.record_self_write("12345"), Err(ClipboardLogicError::TooLarge { bytes: 5, max: 4 }));
        assert_eq!(logic.accept_external_text("12345".into()), Err(ClipboardLogicError::TooLarge { bytes: 5, max: 4 }));
        logic.record_self_write("1234").unwrap();
        assert_eq!(logic.accept_external_text(String::new()).unwrap(), None);
        assert_eq!(logic.current_text(), None);
        assert!(!logic.is_self_owned());

        logic.set_max_bytes(8);
        assert_eq!(logic.max_bytes(), 8);
        assert!(logic.record_self_write("12345678").is_ok());
        assert_eq!(
            logic.accept_external_text("123456789".into()),
            Err(ClipboardLogicError::TooLarge { bytes: 9, max: 8 })
        );
    }
}
