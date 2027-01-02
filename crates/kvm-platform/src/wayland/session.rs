//! 常驻 `RemoteDesktop` 门户会话、持久化恢复令牌与剪贴板挂接。

use std::fs;
use std::io;
use std::os::fd::OwnedFd as StdOwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tracing::warn;

use super::portal::{
    IFACE_CLIPBOARD, IFACE_REMOTE_DESKTOP, IFACE_SESSION, PortalClient, empty_options, get_bool, get_object_or_string,
    get_str, options, ov_str, ov_u32,
};
use crate::PlatformError;

pub const REMOTE_DESKTOP_TOKEN_FILE: &str = "remote-desktop.token";
pub const INPUT_CAPTURE_TOKEN_FILE: &str = "input-capture.token";
pub const APP_NAME: &str = "EdgeKVM";

/// 会话配置（令牌保存目录、应用名与剪贴板上限）。
#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub config_dir: PathBuf,
    pub app_name: String,
    pub max_clipboard_bytes: usize,
}

impl SessionConfig {
    pub fn new(config_dir: impl Into<PathBuf>) -> Self {
        Self {
            config_dir: config_dir.into(),
            app_name: APP_NAME.to_owned(),
            max_clipboard_bytes: super::clipboard_logic::DEFAULT_MAX_CLIPBOARD_BYTES,
        }
    }

    pub fn from_env() -> Self {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
            .unwrap_or_else(|| PathBuf::from(".config"));
        Self::new(base.join("edgekvm"))
    }

    pub fn token_store(&self) -> RestoreTokenStore {
        RestoreTokenStore::new(self.config_dir.clone())
    }
}

/// 恢复令牌存储：位于用户配置目录，文件权限严格 `0600`，原子替换写入。
#[derive(Debug, Clone)]
pub struct RestoreTokenStore {
    dir: PathBuf,
}

impl RestoreTokenStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    pub fn load(&self, name: &str) -> Option<String> {
        let raw = fs::read_to_string(self.path(name)).ok()?;
        let token = raw.trim();
        if token.is_empty() { None } else { Some(token.to_owned()) }
    }

    pub fn save(&self, name: &str, token: &str) -> io::Result<()> {
        let token = token.trim();
        if token.is_empty() {
            return Ok(());
        }
        fs::create_dir_all(&self.dir)?;
        let _ = fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700));
        let path = self.path(name);
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, token.as_bytes())?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
        fs::rename(&tmp, &path)?;
        Ok(())
    }

    pub fn clear(&self, name: &str) {
        let _ = fs::remove_file(self.path(name));
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

/// 常驻 `RemoteDesktop` 会话：全天候用于注入与剪贴板，断开后可用恢复令牌无感重建。
pub struct RemoteDesktopSession {
    client: PortalClient,
    session_handle: String,
    clipboard_enabled: bool,
    token_store: RestoreTokenStore,
    closed: AtomicBool,
}

impl RemoteDesktopSession {
    pub async fn open(config: &SessionConfig) -> Result<Arc<Self>, PlatformError> {
        let client = PortalClient::connect().await?;
        let token_store = config.token_store();
        let mut allow_stale_token_retry = true;

        loop {
            let saved_token = token_store.load(REMOTE_DESKTOP_TOKEN_FILE);
            let used_restore_token = saved_token.is_some();
            let session_handle = create_remote_desktop_session(&client).await?;

            // 剪贴板必须挂接在常驻 RemoteDesktop 会话上，并在 Start 之前请求。
            client
                .call_no_reply(IFACE_CLIPBOARD, "RequestClipboard", &(session_handle.as_str(), empty_options()))
                .await?;

            let select_token = client.new_token("sd");
            let mut select_opts =
                options([("handle_token", ov_str(&select_token)), ("types", ov_u32(3)), ("persist_mode", ov_u32(2))]);
            if let Some(token) = &saved_token {
                select_opts.insert("restore_token", ov_str(token));
            }
            let select_body = (session_handle.as_str(), select_opts);
            client.call_request(IFACE_REMOTE_DESKTOP, "SelectDevices", &select_token, &select_body).await?;

            let start_token = client.new_token("st");
            let start_opts = options([("handle_token", ov_str(&start_token))]);
            let start_body = (session_handle.as_str(), "", start_opts);
            let results = client.call_request(IFACE_REMOTE_DESKTOP, "Start", &start_token, &start_body).await?;

            let clipboard_enabled = get_bool(&results, "clipboard_enabled").unwrap_or(false);
            if let Some(token) = get_str(&results, "restore_token")
                && !token.is_empty()
            {
                let _ = token_store.save(REMOTE_DESKTOP_TOKEN_FILE, &token);
            }

            // 旧 restore_token 陷阱：若恢复的令牌是在未授权剪贴板时签发的，丢弃并重新授权一次。
            if should_retry_without_token(clipboard_enabled, used_restore_token, allow_stale_token_retry) {
                allow_stale_token_retry = false;
                let _ = close_portal_session(&client, &session_handle).await;
                token_store.clear(REMOTE_DESKTOP_TOKEN_FILE);
                continue;
            }

            return Ok(Arc::new(Self {
                client,
                session_handle,
                clipboard_enabled,
                token_store,
                closed: AtomicBool::new(false),
            }));
        }
    }

    pub fn client(&self) -> &PortalClient {
        &self.client
    }

    pub fn session_handle(&self) -> &str {
        &self.session_handle
    }

    pub fn clipboard_enabled(&self) -> bool {
        self.clipboard_enabled
    }

    pub fn token_store(&self) -> &RestoreTokenStore {
        &self.token_store
    }

    pub async fn connect_to_eis(&self) -> Result<UnixStream, PlatformError> {
        let fd = self
            .client
            .call_fd(IFACE_REMOTE_DESKTOP, "ConnectToEIS", &(self.session_handle.as_str(), empty_options()))
            .await?;
        let stream = UnixStream::from(fd);
        stream.set_nonblocking(true)?;
        Ok(stream)
    }

    pub async fn set_selection_text(&self, mime_types: &[&str]) -> Result<(), PlatformError> {
        let opts = options([("mime_types", super::portal::ov_str_list(mime_types))]);
        self.client.call_no_reply(IFACE_CLIPBOARD, "SetSelection", &(self.session_handle.as_str(), opts)).await
    }

    pub async fn selection_read_fd(&self, mime: &str) -> Result<StdOwnedFd, PlatformError> {
        self.client.call_fd(IFACE_CLIPBOARD, "SelectionRead", &(self.session_handle.as_str(), mime)).await
    }

    pub async fn selection_write_fd(&self, serial: u32) -> Result<StdOwnedFd, PlatformError> {
        self.client.call_fd(IFACE_CLIPBOARD, "SelectionWrite", &(self.session_handle.as_str(), serial)).await
    }

    pub async fn selection_write_done(&self, serial: u32, success: bool) -> Result<(), PlatformError> {
        self.client
            .call_no_reply(IFACE_CLIPBOARD, "SelectionWriteDone", &(self.session_handle.as_str(), serial, success))
            .await
    }

    pub async fn close(&self) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            let _ = close_portal_session(&self.client, &self.session_handle).await;
        }
    }
}

impl Drop for RemoteDesktopSession {
    fn drop(&mut self) {
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let client = self.client.clone();
            let session_handle = self.session_handle.clone();
            handle.spawn(async move {
                let _ = close_portal_session(&client, &session_handle).await;
            });
        }
    }
}

pub fn should_retry_without_token(clipboard_enabled: bool, used_restore_token: bool, allow_retry: bool) -> bool {
    !clipboard_enabled && used_restore_token && allow_retry
}

async fn create_remote_desktop_session(client: &PortalClient) -> Result<String, PlatformError> {
    let handle_token = client.new_token("rd");
    let session_token = client.new_token("sess");
    let opts = options([("handle_token", ov_str(&handle_token)), ("session_handle_token", ov_str(&session_token))]);
    let results = client.call_request(IFACE_REMOTE_DESKTOP, "CreateSession", &handle_token, &opts).await?;
    get_object_or_string(&results, "session_handle")
        .ok_or_else(|| PlatformError::Unavailable("RemoteDesktop.CreateSession returned no session_handle".into()))
}

pub async fn close_portal_session(client: &PortalClient, session_handle: &str) -> Result<(), PlatformError> {
    client.call_on(session_handle, IFACE_SESSION, "Close", &()).await.map(|_| ()).map_err(|err| {
        warn!(%session_handle, error = %err, "failed to close portal session");
        err
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("edgekvm-{label}-{}-{seq}", std::process::id()))
    }

    #[test]
    fn token_store_roundtrips_with_0600_permissions_and_clears() {
        let dir = temp_dir("token");
        let _ = fs::remove_dir_all(&dir);
        let store = RestoreTokenStore::new(&dir);
        assert_eq!(store.load(REMOTE_DESKTOP_TOKEN_FILE), None);
        store.save(REMOTE_DESKTOP_TOKEN_FILE, "  tok-abc \n").unwrap();
        assert_eq!(store.load(REMOTE_DESKTOP_TOKEN_FILE).as_deref(), Some("tok-abc"));
        let mode = fs::metadata(store.path(REMOTE_DESKTOP_TOKEN_FILE)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        store.clear(REMOTE_DESKTOP_TOKEN_FILE);
        assert_eq!(store.load(REMOTE_DESKTOP_TOKEN_FILE), None);
        store.save(INPUT_CAPTURE_TOKEN_FILE, "cap").unwrap();
        assert_eq!(store.load(INPUT_CAPTURE_TOKEN_FILE).as_deref(), Some("cap"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_token_is_not_saved_and_config_builds_store() {
        let dir = temp_dir("config");
        let _ = fs::remove_dir_all(&dir);
        let config = SessionConfig::new(&dir);
        let store = config.token_store();
        store.save(REMOTE_DESKTOP_TOKEN_FILE, "   ").unwrap();
        assert_eq!(store.load(REMOTE_DESKTOP_TOKEN_FILE), None);
        assert_eq!(store.dir(), dir.as_path());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_restore_token_retries_only_once_when_clipboard_missing() {
        assert!(should_retry_without_token(false, true, true));
        assert!(!should_retry_without_token(false, true, false));
        assert!(!should_retry_without_token(true, true, true));
        assert!(!should_retry_without_token(false, false, true));
    }
}
