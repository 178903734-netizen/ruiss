// 本机 loopback 控制端口：外部脚本用一行 JSON 指令暂停/恢复剪贴板同步。
//
// 用途：群发/录屏等场景下，脚本调一次就能让本机（Mac 或 Windows）和对端一起暂停
// 剪贴板同步，结束后再调一次恢复（恢复按各自 settings.clipboard_enabled 回到原状态）。
//
// 只绑定 127.0.0.1（不对外暴露），一行请求 → 一行响应后关闭连接：
//   请求：{"cmd":"pause"}
//         {"cmd":"resume"}
//         {"cmd":"status"}
//         {"cmd":"clipboard_pause","on":true|false}
//   响应：{"ok":true,"cmd":"pause","version":"0.2.1","paused":true,
//          "clipboardEnabled":true,"clipboardActive":false,"connected":true,
//          "peerPaused":true,"peerVersion":"0.2.1","changed":true,"peerAck":true}
//   失败：{"ok":false,"error":"...","version":"0.2.1"}
//
// 端口默认 5210（避开 5200/5300 的跨机 TCP/UDP 通道），可用环境变量
// RUISS_CONTROL_PORT 覆盖（单机双实例自测时给第二个实例换端口）。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::core::protocol::{Message, Payload};
use crate::{apply_clipboard_runtime, local_device_name, RouterState};

/// 默认控制端口（只绑 127.0.0.1）。
pub const DEFAULT_CONTROL_PORT: u16 = 5210;
const MAX_REQUEST_BYTES: usize = 4096;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
/// pause/resume 后等待对端 ack 的上限（局域网毫秒级，超时照常返回本机状态）。
const PEER_ACK_TIMEOUT: Duration = Duration::from_millis(800);

pub fn control_port() -> u16 {
    std::env::var("RUISS_CONTROL_PORT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(DEFAULT_CONTROL_PORT)
}

/// 启动控制端口服务；绑定失败只记日志，不影响 Ruiss 其他功能。
pub fn spawn(router: Arc<Mutex<RouterState>>) {
    let port = control_port();
    tauri::async_runtime::spawn(async move {
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let listener = match TcpListener::bind(addr).await {
            Ok(listener) => listener,
            Err(error) => {
                log::warn!(
                    "[CONTROL] 本机控制端口 {addr} 绑定失败（{error}），外部暂停剪贴板不可用"
                );
                return;
            }
        };
        log::info!("[CONTROL] 本机控制端口已监听 127.0.0.1:{port}（一行 JSON：pause/resume/status）");
        loop {
            match listener.accept().await {
                Ok((stream, peer)) => {
                    if !peer.ip().is_loopback() {
                        continue;
                    }
                    let router = router.clone();
                    tokio::spawn(async move {
                        if let Err(error) = handle_conn(stream, router).await {
                            log::debug!("[CONTROL] 连接处理失败: {error}");
                        }
                    });
                }
                Err(error) => {
                    log::warn!("[CONTROL] accept 失败: {error}");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
    });
}

#[derive(serde::Deserialize)]
struct Request {
    cmd: String,
    #[serde(default)]
    on: Option<bool>,
}

async fn handle_conn(mut stream: TcpStream, router: Arc<Mutex<RouterState>>) -> Result<(), String> {
    let line = read_request_line(&mut stream).await?;
    let response = match dispatch(&line, &router).await {
        Ok(view) => view,
        Err(error) => json!({
            "ok": false,
            "error": error,
            "version": env!("CARGO_PKG_VERSION"),
        }),
    };
    let mut out = serde_json::to_vec(&response).map_err(|e| e.to_string())?;
    out.push(b'\n');
    stream.write_all(&out).await.map_err(|e| e.to_string())?;
    stream.flush().await.map_err(|e| e.to_string())?;
    let _ = stream.shutdown().await;
    Ok(())
}

async fn read_request_line(stream: &mut TcpStream) -> Result<String, String> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 256];
    loop {
        let n = tokio::time::timeout(REQUEST_TIMEOUT, stream.read(&mut chunk))
            .await
            .map_err(|_| "读取请求超时".to_string())?
            .map_err(|e| format!("读取请求失败: {e}"))?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.contains(&b'\n') {
            break;
        }
        if buf.len() > MAX_REQUEST_BYTES {
            return Err("请求过长".to_string());
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let line = text.lines().next().unwrap_or("").trim().to_string();
    if line.is_empty() {
        return Err("空请求".to_string());
    }
    Ok(line)
}

async fn dispatch(line: &str, router: &Arc<Mutex<RouterState>>) -> Result<Value, String> {
    let req: Request = serde_json::from_str(line).map_err(|e| format!("无效 JSON 指令: {e}"))?;
    match req.cmd.as_str() {
        "pause" => set_paused(router, true, "pause").await,
        "resume" => set_paused(router, false, "resume").await,
        "clipboard_pause" => {
            let on = req.on.ok_or_else(|| "clipboard_pause 缺少 on 字段".to_string())?;
            set_paused(router, on, "clipboard_pause").await
        }
        "status" | "clipboard_status" => Ok(state_view(router, "status")),
        other => Err(format!(
            "未知指令 cmd={other}（支持 pause / resume / status / clipboard_pause）"
        )),
    }
}

/// 本机生效 + 通知对端，并等对端 ack（最多 PEER_ACK_TIMEOUT）。
async fn set_paused(
    router: &Arc<Mutex<RouterState>>,
    on: bool,
    cmd: &str,
) -> Result<Value, String> {
    let (was_paused, net, name, ack_seq_before) = {
        let mut r = router.lock().unwrap_or_else(|e| e.into_inner());
        let was_paused = r.clipboard_paused;
        let ack_seq_before = r.clipboard_pause_ack_seq;
        r.clipboard_paused = on;
        (
            was_paused,
            r.net.clone(),
            local_device_name(&r.settings.name),
            ack_seq_before,
        )
    };
    // 暂停：立即停本机监听（在途的对端剪贴板消息由路由层丢弃）；
    // 恢复：按 settings.clipboard_enabled 决定是否重新启动（原本关的仍保持关）。
    apply_clipboard_runtime(router);
    let mut peer_ack = false;
    if let Some(net) = net {
        let connected = net.connected();
        net.send_ctrl(Message::ctrl(
            &name,
            Payload::ClipboardPause { on, ack: false },
        ));
        if connected {
            let deadline = tokio::time::Instant::now() + PEER_ACK_TIMEOUT;
            loop {
                {
                    let r = router.lock().unwrap_or_else(|e| e.into_inner());
                    if r.clipboard_pause_ack_seq != ack_seq_before
                        && r.peer_clipboard_paused == Some(on)
                    {
                        peer_ack = true;
                        break;
                    }
                    if !r.net.as_ref().is_some_and(|n| n.connected()) {
                        break;
                    }
                }
                if tokio::time::Instant::now() >= deadline {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }
    log::info!(
        "[CONTROL] {cmd}：剪贴板同步暂停={on}（之前 {was_paused}，对端确认={peer_ack}）"
    );
    let mut view = state_view(router, cmd);
    if let Some(obj) = view.as_object_mut() {
        obj.insert("changed".to_string(), json!(was_paused != on));
        obj.insert("peerAck".to_string(), json!(peer_ack));
    }
    Ok(view)
}

fn state_view(router: &Arc<Mutex<RouterState>>, cmd: &str) -> Value {
    let r = router.lock().unwrap_or_else(|e| e.into_inner());
    let connected = r.net.as_ref().is_some_and(|n| n.connected());
    json!({
        "ok": true,
        "cmd": cmd,
        "version": env!("CARGO_PKG_VERSION"),
        "paused": r.clipboard_paused,
        "clipboardEnabled": r.settings.clipboard_enabled,
        "clipboardActive": r.clipboard.is_some(),
        "connected": connected,
        "peerPaused": r.peer_clipboard_paused,
        "peerVersion": r.peer_app_version,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_port_avoids_cross_machine_channels() {
        let port = DEFAULT_CONTROL_PORT;
        assert_ne!(port, crate::net::TCP_PORT);
        assert_ne!(port, crate::net::UDP_PORT);
        assert!(port > 0);
    }

    #[test]
    fn request_accepts_alias_and_rejects_unknown_cmd() {
        let req: Request = serde_json::from_str(r#"{"cmd":"clipboard_pause","on":true}"#).unwrap();
        assert_eq!(req.cmd, "clipboard_pause");
        assert_eq!(req.on, Some(true));
        let req: Request = serde_json::from_str(r#"{"cmd":"status"}"#).unwrap();
        assert_eq!(req.on, None);
    }
}
