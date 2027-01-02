//! Ubuntu GNOME Wayland 本机屏组读取：`org.gnome.Mutter.DisplayConfig.GetCurrentState` + `MonitorsChanged`。

use std::collections::HashMap;
use std::time::Duration;

use std::sync::{Arc, RwLock};

use futures_util::StreamExt;
use kvm_event::DeviceId;
use kvm_layout::DisplayGroup;
use zbus::{Connection, MatchRule, MessageStream, OwnedVariant};

use super::mutter::{
    MutterLayoutMode, MutterLogicalMonitor, MutterMonitor, MutterMonitorMode, MutterState,
    logical_monitors_to_display_group,
};
use super::portal::{get_bool, get_str};
use crate::{DisplayGroupProvider, PlatformError};

pub const MUTTER_DEST: &str = "org.gnome.Mutter.DisplayConfig";
pub const MUTTER_PATH: &str = "/org/gnome/Mutter/DisplayConfig";
pub const MUTTER_IFACE: &str = "org.gnome.Mutter.DisplayConfig";

const MUTTER_TIMEOUT: Duration = Duration::from_secs(5);

type RawMode = (String, i32, i32, f64, f64, Vec<f64>, HashMap<String, OwnedVariant>);
type RawMonitor = ((String, String, String, String), Vec<RawMode>, HashMap<String, OwnedVariant>);
type RawLogicalMonitor =
    (i32, i32, f64, u32, bool, Vec<(String, String, String, String)>, HashMap<String, OwnedVariant>);
type RawState = (u32, Vec<RawMonitor>, Vec<RawLogicalMonitor>, HashMap<String, OwnedVariant>);

/// 读取 Mutter 当前显示配置并折算为逻辑本机屏组。
pub async fn fetch_display_group(
    conn: &Connection,
    device_id: DeviceId,
    display_rev: u64,
) -> Result<DisplayGroup, PlatformError> {
    let call = conn.call_method(Some(MUTTER_DEST), MUTTER_PATH, Some(MUTTER_IFACE), "GetCurrentState", &());
    let msg = match tokio::time::timeout(MUTTER_TIMEOUT, call).await {
        Ok(Ok(msg)) => msg,
        Ok(Err(err)) => {
            return Err(PlatformError::Unavailable(format!("Mutter DisplayConfig unavailable: {err}")));
        }
        Err(_) => return Err(PlatformError::Timeout("Mutter GetCurrentState")),
    };
    let raw: RawState = msg
        .body()
        .deserialize()
        .map_err(|err| PlatformError::Unavailable(format!("Mutter GetCurrentState decode failed: {err}")))?;
    let state = parse_raw_state(raw);
    logical_monitors_to_display_group(&state, device_id, display_rev)
        .map_err(|err| PlatformError::Unavailable(format!("Mutter display parse failed: {err}")))
}

/// 把 Mutter D-Bus 原始元组转换为纯数据 [`MutterState`]。
pub fn parse_raw_state(raw: RawState) -> MutterState {
    let (serial, monitors, logical_monitors, properties) = raw;
    let layout_mode = match properties.get("layout-mode").and_then(|v| <u32>::try_from(v).ok()) {
        Some(2) => MutterLayoutMode::Physical,
        _ => MutterLayoutMode::Logical,
    };
    let monitors = monitors
        .into_iter()
        .map(|((connector, vendor, product, serial), modes, props)| MutterMonitor {
            connector,
            vendor,
            product,
            serial,
            modes: modes
                .into_iter()
                .map(|(id, width, height, refresh_rate, preferred_scale, supported_scales, mode_props)| {
                    MutterMonitorMode {
                        id,
                        width,
                        height,
                        refresh_rate,
                        preferred_scale,
                        supported_scales,
                        is_current: get_bool(&mode_props, "is-current").unwrap_or(false),
                        is_preferred: get_bool(&mode_props, "is-preferred").unwrap_or(false),
                    }
                })
                .collect(),
            is_builtin: get_bool(&props, "is-builtin").unwrap_or(false),
            display_name: get_str(&props, "display-name"),
        })
        .collect();
    let logical_monitors = logical_monitors
        .into_iter()
        .map(|(x, y, scale, transform, primary, connectors, _props)| MutterLogicalMonitor {
            x,
            y,
            scale,
            transform,
            primary,
            connectors: connectors.into_iter().map(|(connector, _, _, _)| connector).collect(),
        })
        .collect();
    MutterState { serial, layout_mode, monitors, logical_monitors }
}

/// 连接会话 D-Bus 的 GNOME Mutter 本机屏组提供者。
pub struct WaylandDisplayGroup {
    conn: Connection,
    device_id: DeviceId,
    rev: u64,
    group: Arc<RwLock<DisplayGroup>>,
    signals: MessageStream,
}

impl WaylandDisplayGroup {
    pub async fn open(device_id: DeviceId) -> Result<Self, PlatformError> {
        let conn = Connection::session()
            .await
            .map_err(|err| PlatformError::Unavailable(format!("session D-Bus unavailable: {err}")))?;
        Self::open_with_connection(conn, device_id, 1).await
    }

    pub async fn open_with_connection(
        conn: Connection,
        device_id: DeviceId,
        initial_rev: u64,
    ) -> Result<Self, PlatformError> {
        let rule = MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(MUTTER_DEST)
            .path(MUTTER_PATH)
            .interface(MUTTER_IFACE)
            .member("MonitorsChanged")
            .build()
            .map_err(|err| PlatformError::Unavailable(format!("Mutter signal rule failed: {err}")))?;
        let signals = MessageStream::for_match_rule(rule, &conn, None)
            .await
            .map_err(|err| PlatformError::Unavailable(format!("Mutter signal subscribe failed: {err}")))?;
        let group = Arc::new(RwLock::new(fetch_display_group(&conn, device_id, initial_rev).await?));
        Ok(Self { conn, device_id, rev: initial_rev, group, signals })
    }

    pub fn cached_group(&self) -> DisplayGroup {
        self.group.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// 返回与注入器共享的最新本机屏组快照句柄（热插拔时自动更新）。
    pub fn shared_group(&self) -> Arc<RwLock<DisplayGroup>> {
        self.group.clone()
    }
}

impl DisplayGroupProvider for WaylandDisplayGroup {
    async fn current_display_group(&self) -> Result<DisplayGroup, PlatformError> {
        Ok(self.cached_group())
    }

    async fn next_change(&mut self) -> Result<DisplayGroup, PlatformError> {
        match self.signals.next().await {
            Some(_) => {
                let next_rev = self.rev.saturating_add(1);
                let group = fetch_display_group(&self.conn, self.device_id, next_rev).await?;
                self.rev = next_rev;
                *self.group.write().unwrap_or_else(|e| e.into_inner()) = group.clone();
                Ok(group)
            }
            None => Err(PlatformError::Closed),
        }
    }
}

/// 供其他模块（如捕获层热插拔重建）复用的屏组查询。
pub async fn query_group(conn: &Connection, device_id: DeviceId, rev: u64) -> Result<DisplayGroup, PlatformError> {
    fetch_display_group(conn, device_id, rev).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_layout::{ScreenId, ScreenKind};

    fn props(items: &[(&str, OwnedVariant)]) -> HashMap<String, OwnedVariant> {
        items.iter().map(|(k, v)| ((*k).into(), v.clone())).collect()
    }

    fn mode(id: &str, w: i32, h: i32, current: bool, preferred: bool) -> RawMode {
        (
            id.into(),
            w,
            h,
            60.0,
            1.0,
            vec![1.0],
            props(&[("is-current", OwnedVariant::from(current)), ("is-preferred", OwnedVariant::from(preferred))]),
        )
    }

    #[test]
    fn parses_realistic_mutter_dbus_tuple_with_fractional_scale_and_portrait() {
        let raw: RawState = (
            77,
            vec![
                (
                    ("eDP-1".into(), "BOE".into(), "Panel".into(), "001".into()),
                    vec![mode("pref", 3840, 2400, false, true), mode("cur", 3840, 2160, true, false)],
                    props(&[
                        ("is-builtin", OwnedVariant::from(true)),
                        ("display-name", super::super::portal::ov_str("BOE 0x095F")),
                    ]),
                ),
                (
                    ("DP-1".into(), "Dell".into(), "U2723".into(), "002".into()),
                    vec![mode("fhd", 1920, 1080, true, true)],
                    props(&[("display-name", super::super::portal::ov_str("Dell U2723"))]),
                ),
            ],
            vec![
                (
                    0,
                    0,
                    1.5,
                    0,
                    true,
                    vec![("eDP-1".into(), "BOE".into(), "Panel".into(), "001".into())],
                    HashMap::new(),
                ),
                (
                    2560,
                    0,
                    1.0,
                    3,
                    false,
                    vec![("DP-1".into(), "Dell".into(), "U2723".into(), "002".into())],
                    HashMap::new(),
                ),
            ],
            props(&[("layout-mode", OwnedVariant::from(1u32))]),
        );
        let state = parse_raw_state(raw);
        assert_eq!(state.serial, 77);
        assert_eq!(state.layout_mode, MutterLayoutMode::Logical);
        assert_eq!(state.monitors.len(), 2);
        assert!(state.monitors[0].is_builtin);
        assert_eq!(state.monitors[0].display_name.as_deref(), Some("BOE 0x095F"));

        let group = logical_monitors_to_display_group(&state, DeviceId([8; 32]), 5).unwrap();
        assert_eq!(group.primary, ScreenId::from("eDP-1"));
        let edp = group.screen(&ScreenId::from("eDP-1")).unwrap();
        assert_eq!((edp.x, edp.y, edp.w, edp.h), (0, 0, 2560, 1440));
        assert_eq!(edp.scale_milli, 1500);
        assert_eq!(edp.kind, ScreenKind::Internal);
        let dp = group.screen(&ScreenId::from("DP-1")).unwrap();
        assert_eq!((dp.x, dp.y, dp.w, dp.h), (2560, 0, 1080, 1920));
        assert_eq!(dp.kind, ScreenKind::External);
    }
}
