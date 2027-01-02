//! 四项完整可控的内存假替身，脱离真实键鼠与桌面环境即可驱动全部平台边界测试。

pub mod mock_capture;
pub mod mock_clipboard;
pub mod mock_display;
pub mod mock_inject;

pub use mock_capture::{MockEdgeCapture, MockEdgeCaptureHandle, ReleaseCall};
pub use mock_clipboard::{MockTextClipboard, MockTextClipboardHandle, WriteRecord};
pub use mock_display::{MockDisplayGroupHandle, MockDisplayGroupProvider};
pub use mock_inject::{MockInputInjector, WarpCall};
