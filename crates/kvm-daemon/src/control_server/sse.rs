//! 本机控制接口的 SSE（`GET /api/events`）实时推送流。

use std::time::Duration;

use tokio::net::TcpStream;
use tokio::sync::{broadcast, watch};

use crate::control_api::ErrorBody;
use crate::daemon_handle::DaemonHandle;
use crate::daemon_state::{DaemonEvent, DaemonSnapshot};

use super::http::{write_all_timed, write_json_response};

fn format_sse(event: &str, data: &str) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

async fn write_sse_snapshot(stream: &mut TcpStream, snapshot: &DaemonSnapshot) -> std::io::Result<()> {
    let data = serde_json::to_string(snapshot).map_err(std::io::Error::other)?;
    write_all_timed(stream, format_sse("snapshot", &data).as_bytes()).await
}

async fn write_sse_event(stream: &mut TcpStream, event: &DaemonEvent) -> std::io::Result<()> {
    let data = serde_json::to_string(event).map_err(std::io::Error::other)?;
    write_all_timed(stream, format_sse("daemon_event", &data).as_bytes()).await
}

pub(super) async fn handle_sse(mut stream: TcpStream, handle: DaemonHandle, mut shutdown_rx: watch::Receiver<bool>) {
    // 先订阅事件再取快照，避免快照与实时流之间漏事件；重复快照事件对控制界面是幂等的。
    let mut events = handle.subscribe();
    let snapshot = match handle.snapshot().await {
        Ok(snapshot) => snapshot,
        Err(err) => {
            let body = ErrorBody::new("daemon_error", err.to_string());
            write_json_response(&mut stream, 500, &serde_json::to_string(&body).unwrap_or_default()).await;
            return;
        }
    };
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n\
                X-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n";
    if write_all_timed(&mut stream, head.as_bytes()).await.is_err() {
        return;
    }
    if write_sse_snapshot(&mut stream, &snapshot).await.is_err() {
        return;
    }
    let mut keepalive = tokio::time::interval(Duration::from_secs(15));
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    keepalive.tick().await;
    loop {
        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            received = events.recv() => match received {
                Ok(event) => {
                    if write_sse_event(&mut stream, &event).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    // 事件积压被覆盖时补发一份最新快照，让控制界面重新对齐状态。
                    match handle.snapshot().await {
                        Ok(fresh) => {
                            if write_sse_snapshot(&mut stream, &fresh).await.is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                Err(broadcast::error::RecvError::Closed) => break,
            },
            _ = keepalive.tick() => {
                if write_all_timed(&mut stream, b": keep-alive\n\n").await.is_err() {
                    break;
                }
            }
        }
    }
}
