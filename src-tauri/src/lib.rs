// Ruiss 核心：Tauri 启动、托盘菜单、设置窗口、命令。
//
// M0：托盘 + 设置窗口。
// M2：双机打通 —— 常驻捕获 → 仲裁（边缘停留/令牌，core/arbiter）→
//     网络（TCP 按键点击控制 + UDP 鼠标移动，net/）→ 对端注入。
//
// 事件流：
//   本机捕获(platform) → Router 闭包 → Arbiter → 网络
//   网络 incoming → 路由任务 → Arbiter（令牌）→ 注入(platform)

mod clipboard;
mod control;
mod core;
mod file_transfer;
mod net;
mod platform;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tauri::menu::{Menu, MenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Emitter, Manager, State};

use crate::core::arbiter::{Action, Arbiter, Layout, Mode};
use crate::core::keys::{translate_windows_shortcut_to_mac, Key, ModifierState, NativeShortcut};
use crate::core::protocol::{Message, Payload};

/// Tauri 入口。
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // 初始化日志（debug 输出到控制台）
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    // 全局 panic hook：任何线程 panic 时恢复系统光标。
    // hide_cursor() 使用 SetSystemCursor 替换系统光标资源为透明图标，
    // 这是系统级修改，进程退出/crash 不会自动恢复。如果 panic 发生在
    // hide_cursor 和 show_cursor 之间（例如钩子线程崩溃），光标会永久消失，
    // 用户看不到鼠标、无法操作，只能硬重启。panic hook 保证光标至少能恢复。
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // 幂等 + 防重入：hook 自己绝不能再 panic 递归。
        // 恢复动作两件：把系统光标从"透明替换"还原（SetSystemCursor 不随进程
        // 退出还原），以及解除本机输入屏蔽（否则 panic 后键盘点击全部失效）。
        static HOOK_ACTIVE: std::sync::atomic::AtomicBool =
            std::sync::atomic::AtomicBool::new(false);
        if !HOOK_ACTIVE.swap(true, Ordering::SeqCst) {
            platform::show_cursor();
            platform::set_local_input_blocked(false);
            HOOK_ACTIVE.store(false, Ordering::SeqCst);
        }
        default_hook(info);
    }));

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            setup_tray(app)?;
            // 启动兜底：恢复上次可能残留的光标状态（Ruiss 被强杀后光标计数可能仍为负）。
            // Windows 上 show_cursor 还会做逐项像素兜底（注册表为空的 IBeam/Crosshair
            // 光靠 SPI_SETCURSORS 刷不回来）；Mac 上会无条件把光标显示切回来。
            platform::show_cursor();

            let injector = Arc::new(platform::InputInjector::new());
            let router = Arc::new(Mutex::new(RouterState::new(
                load_settings(app.handle()),
                injector.clone(),
            )));

            app.manage(router.clone());

            // 本机 loopback 控制端口：外部脚本可暂停/恢复剪贴板同步（两端一起）
            control::spawn(router.clone());

            // 开机自启对齐：设置里开了就确保系统已注册（防升级/移动程序后注册失效）
            if router
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .settings
                .autostart
            {
                if let Err(e) = platform::set_autostart(true) {
                    log::error!("开机自启注册失败: {e}");
                }
            }

            // 常驻捕获（自测/跨屏都要用；失败则 app 照常可用，仅无输入功能）
            match start_capturer(router.clone()) {
                Ok(c) => {
                    router.lock().unwrap_or_else(|e| e.into_inner()).capture_ok = true;
                    app.manage(CapturerHandle(c));
                }
                Err(e) => {
                    log::error!("输入捕获启动失败（自测/跨屏不可用）: {e}");
                    // Mac 上常见原因：未授予辅助功能权限
                    log::error!(
                        "若在 Mac 上：请到 系统设置 → 隐私与安全性 → 辅助功能 授权后重启应用"
                    );
                }
            }

            // 空闲心跳：光标停在边缘不动也能触发跨屏判定
            spawn_tick_task(router.clone());
            platform::start_drag_path_probe();

            // 文件接收器（监听对端 FileStart/Chunk/End，写下载目录 + 写剪贴板 + 通知前端）
            let receive_dir = router
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .settings
                .receive_dir
                .clone();
            let file_receiver = Arc::new(file_transfer::FileReceiver::new(
                app.handle().clone(),
                &receive_dir,
            ));
            {
                let mut r = router.lock().unwrap_or_else(|e| e.into_inner());
                r.file_receiver = Some(file_receiver.clone());
            }
            let cleanup_receiver = file_receiver.clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(15)).await;
                    cleanup_receiver.cleanup_stale(Duration::from_secs(60));
                }
            });

            // 若已配置对端 IP，启动网络
            if !router
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .settings
                .peer_ip
                .trim()
                .is_empty()
            {
                let r = router.clone();
                let app_handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    if let Err(e) = apply_link_config(&r, &app_handle).await {
                        log::error!("网络启动失败: {e}");
                    }
                });
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_settings,
            save_settings,
            get_net_status,
            send_file,
            pick_and_send_file,
            pick_and_send_folder,
            pick_receive_directory,
            cancel_file_transfer,
            retry_file_transfer,
        ])
        .run(tauri::generate_context!())
        .expect("error while running Ruiss");
    // 退出兜底：还原系统光标（SetSystemCursor 替换不会随进程退出自动还原，
    // 正常退出（托盘退出/关窗）必须走这里恢复）
    platform::show_cursor();
}

/// 托盘：图标 + 右键菜单（显示设置窗口 / 退出）。
fn setup_tray(app: &tauri::App) -> tauri::Result<()> {
    let show = MenuItem::with_id(app, "show", "显示设置窗口", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &quit])?;

    let tray = TrayIconBuilder::with_id("ruiss-tray")
        .icon(app.default_window_icon().unwrap().clone())
        .tooltip("Ruiss — 双机键鼠共享")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => {
                if let Some(win) = app.get_webview_window("settings") {
                    let _ = win.show();
                    let _ = win.set_focus();
                }
            }
            "quit" => app.exit(0),
            _ => {}
        })
        .build(app)?;

    // 托盘对象需保活：挂在 app state 上（Tauri 2 的 tray 由 runtime 持有，此处仅防优化）
    app.manage(TrayHandle(tray));
    Ok(())
}

/// 保活句柄。
struct TrayHandle(tauri::tray::TrayIcon);

/// 捕获器保活句柄。
struct CapturerHandle(platform::InputCapturer);

// ======================== 共享路由状态 ========================

/// 共享路由状态（一把锁，短临界区）。
struct RouterState {
    /// 最近一次保存的设置（name/layout/peerIp 驱动网络与仲裁）
    settings: Settings,
    /// 输入捕获是否可用（Mac 上未授权辅助功能时为 false）
    capture_ok: bool,
    /// 网络已配置时的仲裁器
    arbiter: Option<Arbiter>,
    /// 无锁网络发送句柄
    net: Option<net::NetHandle>,
    /// 网络引擎（持有任务，Drop 即停止）
    engine: Option<net::NetEngine>,
    injector: Arc<platform::InputInjector>,
    /// 剪贴板同步器（Drop 即停止监听）
    clipboard: Option<clipboard::ClipboardSync>,
    /// 外部暂停剪贴板同步（本机控制端口或对端 ClipboardPause 触发）。
    /// 运行期状态，不写回 settings.json；暂停期间不启动监听，对端剪贴板消息也在
    /// 路由层直接丢弃（收发双向都停）。恢复时按 settings.clipboard_enabled 回到暂停前状态。
    clipboard_paused: bool,
    /// 对端最近一次同步过来的暂停状态（收到 ClipboardPause / ack 时更新，未知为 None）。
    peer_clipboard_paused: Option<bool>,
    /// 收到对端 ClipboardPause ack 的计数器（本机控制命令等待确认用）。
    clipboard_pause_ack_seq: u64,
    /// 文件发送器（无状态，可克隆）
    file_sender: Option<file_transfer::FileSender>,
    /// 文件接收器（处理对端 FileStart/Chunk/End）
    file_receiver: Option<Arc<file_transfer::FileReceiver>>,
    /// 本机作为 Source 时的跨屏轮次。收到同轮次 ControlReady 前只缓存移动。
    tx_pointer_session: u64,
    tx_pointer_ready: bool,
    /// 发起 TakeControl 的时刻。看门狗据此判断对端是否在超时内确认接手
    /// （ControlReady 未到 = 对端没接住，需自动回滚，否则光标/输入永久卡死）。
    tx_take_at: Option<Instant>,
    tx_pointer_seq: u64,
    pending_pointer_move: Option<Payload>,
    /// 本机作为 Sink 时当前接受的跨屏轮次及最后 UDP 序号。
    rx_pointer_session: u64,
    rx_pointer_seq: u64,
    /// 控制租约：最近一次收到对端控制类消息（TakeControl/ControlReady/
    /// ControlKeepAlive）的时刻。网络层 Heartbeat 只能证明 TCP 活着，不能证明
    /// 对端应用层还能处理控制权；租约超时即强制归还本机控制。
    last_peer_control: Option<Instant>,
    /// 最近一次发出控制租约心跳的时刻（1s 一次，双向）。
    last_keepalive_sent: Option<Instant>,
    /// 本机作为 Source 最近一次真正发出 UDP 指针帧的时刻。
    tx_last_move_at: Option<Instant>,
    /// 本机作为 Sink 最近一次接受本轮 UDP 指针帧的时刻。
    rx_last_pointer_at: Option<Instant>,
    /// 连续判定"UDP 指针通道已停滞"的次数（防抖动，连续 2 次才释放）。
    udp_stall_strikes: u8,
    /// 对端是否支持控制租约（收到过 ControlKeepAlive 即为 true）。
    /// 兼容旧版本：对端不发租约时绝不能按租约超时释放，否则只升级一台机器
    /// 会让正常跨屏每 3 秒被弹回一次。连接断开时复位。
    peer_supports_lease: bool,
    outgoing_drag: Option<String>,
    incoming_drag: Option<String>,
    peer_app_version: Option<String>,
}

impl RouterState {
    fn new(settings: Settings, injector: Arc<platform::InputInjector>) -> Self {
        Self {
            settings,
            capture_ok: false,
            arbiter: None,
            net: None,
            engine: None,
            injector,
            clipboard: None,
            clipboard_paused: false,
            peer_clipboard_paused: None,
            clipboard_pause_ack_seq: 0,
            file_sender: None,
            file_receiver: None,
            tx_pointer_session: 0,
            tx_pointer_ready: false,
            tx_take_at: None,
            tx_pointer_seq: 0,
            pending_pointer_move: None,
            rx_pointer_session: 0,
            rx_pointer_seq: 0,
            last_peer_control: None,
            last_keepalive_sent: None,
            tx_last_move_at: None,
            rx_last_pointer_at: None,
            udp_stall_strikes: 0,
            peer_supports_lease: false,
            outgoing_drag: None,
            incoming_drag: None,
            peer_app_version: None,
        }
    }
}

fn next_pointer_session() -> u64 {
    static SEED: OnceLock<u64> = OnceLock::new();
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seed = *SEED.get_or_init(|| {
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        time ^ ((std::process::id() as u64) << 32)
    });
    let session = seed.wrapping_add(COUNTER.fetch_add(1, Ordering::Relaxed));
    if session == 0 {
        u64::MAX
    } else {
        session
    }
}

fn merge_pending_pointer(slot: &mut Option<Payload>, next: Payload) {
    if let (
        Some(Payload::MouseMoveRelative { dx, dy }),
        Payload::MouseMoveRelative {
            dx: next_dx,
            dy: next_dy,
        },
    ) = (slot.as_mut(), &next)
    {
        *dx = dx.saturating_add(*next_dx);
        *dy = dy.saturating_add(*next_dy);
        return;
    }
    *slot = Some(next);
}

fn accept_pointer_sequence(
    active_session: u64,
    last_seq: &mut u64,
    session: u64,
    seq: u64,
) -> bool {
    if active_session == 0 || session != active_session || seq <= *last_seq {
        return false;
    }
    *last_seq = seq;
    true
}

fn make_pointer_frame(session: u64, seq: u64, payload: Payload) -> Option<Payload> {
    match payload {
        Payload::MouseMove { x, y, src_w, src_h } => Some(Payload::PointerMove {
            session,
            seq,
            x,
            y,
            src_w,
            src_h,
        }),
        Payload::MouseMoveRelative { dx, dy } => Some(Payload::PointerMoveRelative {
            session,
            seq,
            dx,
            dy,
        }),
        _ => None,
    }
}

#[cfg(test)]
mod pointer_session_tests {
    use super::*;

    #[test]
    fn pending_relative_moves_accumulate_before_ready() {
        let mut pending = Some(Payload::MouseMoveRelative { dx: 4, dy: -2 });
        merge_pending_pointer(&mut pending, Payload::MouseMoveRelative { dx: 3, dy: 5 });
        assert_eq!(pending, Some(Payload::MouseMoveRelative { dx: 7, dy: 3 }));
    }

    #[test]
    fn pending_absolute_move_keeps_latest_position() {
        let mut pending = Some(Payload::MouseMove {
            x: 10,
            y: 20,
            src_w: 100,
            src_h: 100,
        });
        merge_pending_pointer(
            &mut pending,
            Payload::MouseMove {
                x: 80,
                y: 90,
                src_w: 100,
                src_h: 100,
            },
        );
        assert_eq!(
            pending,
            Some(Payload::MouseMove {
                x: 80,
                y: 90,
                src_w: 100,
                src_h: 100,
            })
        );
    }

    #[test]
    fn receiver_accepts_only_current_increasing_sequence() {
        let mut last = 0;
        assert!(accept_pointer_sequence(42, &mut last, 42, 1));
        assert!(!accept_pointer_sequence(42, &mut last, 42, 1));
        assert!(!accept_pointer_sequence(42, &mut last, 42, 0));
        assert!(!accept_pointer_sequence(42, &mut last, 41, 2));
        assert!(accept_pointer_sequence(42, &mut last, 42, 3));
        assert_eq!(last, 3);
    }
}

/// 只在对端确认 TakeControl 后发送 UDP；确认前保留最新绝对位置或累计相对 delta。
fn forward_pointer_move(router: &Mutex<RouterState>, move_payload: Payload) {
    let outgoing = {
        let mut r = match router.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        if r.tx_pointer_session == 0 {
            return;
        }
        if !r.tx_pointer_ready {
            merge_pending_pointer(&mut r.pending_pointer_move, move_payload);
            return;
        }
        r.tx_pointer_seq = r.tx_pointer_seq.saturating_add(1);
        // 记录最近一次真正发出指针帧的时刻：对端报告 UDP 停滞时只在"本机确实
        // 在发移动"期间才判为通道故障，静止不动不会被误判。
        r.tx_last_move_at = Some(Instant::now());
        let session = r.tx_pointer_session;
        let seq = r.tx_pointer_seq;
        let net = r.net.clone();
        let Some(wire) = make_pointer_frame(session, seq, move_payload) else {
            return;
        };
        (net, wire)
    };
    if let (Some(net), payload) = outgoing {
        net.send_pointer(payload);
    }
}

/// 常驻捕获：路由到仲裁/转发。
fn start_capturer(router: Arc<Mutex<RouterState>>) -> Result<platform::InputCapturer, String> {
    let router_cb = router.clone();
    platform::InputCapturer::start(move |payload| {
        // 输入消费线程处理单个事件时 panic 不能让整条捕获链路死掉：一旦它退出，
        // 本机输入既进不了仲裁器、又会继续被钩子吞掉，机器等于失控。
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let actions: Vec<Action> = {
                let mut r = match router_cb.lock() {
                    Ok(g) => g,
                    Err(e) => e.into_inner(),
                };
                let connected = r.net.as_ref().map(|n| n.connected()).unwrap_or(false);
                if !connected {
                    return;
                }
                // Windows mouse bindings are target-native Mac shortcuts. Consume both
                // button transitions while linked; emit one atomic shortcut on press.
                if !platform::TARGET_IS_MAC {
                    let linked_source = r
                        .arbiter
                        .as_ref()
                        .map(|a| a.mode == Mode::Source && a.linked)
                        .unwrap_or(false);
                    if linked_source {
                        if let Some(actions) = mouse_binding_actions(&r.settings, &payload) {
                            actions
                        } else {
                            route_captured_payload(&mut r, payload)
                        }
                    } else {
                        route_captured_payload(&mut r, payload)
                    }
                } else {
                    route_captured_payload(&mut r, payload)
                }
            };
            for action in actions {
                execute_action(&router_cb, action);
            }
        }));
        if outcome.is_err() {
            log::error!("[INPUT] 输入事件处理 panic，已跳过该事件并继续运行");
        }
    })
    .map_err(|e| e.to_string())
}

fn route_captured_payload(r: &mut RouterState, payload: Payload) -> Vec<Action> {
    match &payload {
        Payload::MouseMove { x, y, .. } => match r.arbiter.as_mut() {
            Some(arb) => {
                let (w, h) = platform::screen_size();
                arb.on_cursor(*x, *y, w, h, Instant::now())
            }
            None => Vec::new(),
        },
        _ => match r.arbiter.as_mut() {
            Some(arb) => match arb.on_input(payload) {
                Action::None => Vec::new(),
                action => vec![action],
            },
            None => Vec::new(),
        },
    }
}

/// Some(Vec) means the physical mouse button is handled (an empty Vec disables it).
/// Bindings are recorded with Windows keyboard semantics so clicking a mouse
/// button behaves exactly like pressing the same shortcut on the source keyboard.
fn mouse_binding_actions(settings: &Settings, payload: &Payload) -> Option<Vec<Action>> {
    let Payload::MouseButton { button, down } = payload else {
        return None;
    };
    let binding = match button {
        2 => settings.mouse_middle_shortcut,
        3 => settings.mouse_back_shortcut,
        4 => settings.mouse_forward_shortcut,
        _ => return None,
    };
    if !down {
        return Some(Vec::new());
    }
    Some(match binding {
        Some(source) => {
            let target = translate_windows_shortcut_to_mac(source.modifiers, source.key);
            vec![Action::Forward(Payload::Shortcut {
                shortcut: NativeShortcut {
                    key: target.key,
                    modifiers: target.modifiers,
                },
            })]
        }
        None => Vec::new(),
    })
}

/// 空闲心跳：每 25ms 推进仲裁器停留判定（光标停在边缘不动时也能触发）。
/// Source 侧：发起跨屏；Sink 侧：注入光标停在入口边 → 返回；断线时复位。
fn spawn_tick_task(router: Arc<Mutex<RouterState>>) {
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(25)).await;
            // 这条任务同时承担看门狗、断线复位和紧急解锁，是本机"光标被藏起来 +
            // 输入被吞掉"时唯一的自救通道：绝不允许任何 panic 把它杀掉。
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                for action in tick_once(&router) {
                    execute_action(&router, action);
                }
            }));
            if outcome.is_err() {
                log::error!("[TICK] 心跳任务内 panic：强制归还本机控制后继续运行");
                let mut r = match router.lock() {
                    Ok(g) => g,
                    Err(e) => e.into_inner(),
                };
                force_release(&mut r);
            }
        }
    });
}

/// 清空跨屏轮次状态（不动光标与输入所有权）。
fn clear_pointer_sessions(r: &mut RouterState) {
    r.tx_pointer_session = 0;
    r.tx_pointer_ready = false;
    r.tx_take_at = None;
    r.tx_pointer_seq = 0;
    r.pending_pointer_move = None;
    r.rx_pointer_session = 0;
    r.rx_pointer_seq = 0;
    r.last_peer_control = None;
    r.last_keepalive_sent = None;
    r.tx_last_move_at = None;
    r.rx_last_pointer_at = None;
    r.udp_stall_strikes = 0;
}

/// 强制恢复本机控制状态：还原光标与输入所有权，并清空跨屏轮次。
/// 断线、看门狗超时、紧急解锁热键、tick 内 panic 全部复用这一条路径，
/// 保证"本机光标被藏起来 + 本机点击/键盘被吞掉"这个危险组合在任何异常下都收敛。
fn force_local_reset(r: &mut RouterState) {
    r.injector.reset_keyboard_state();
    platform::show_cursor();
    platform::set_local_input_blocked(false);
    platform::set_sink_active(false);
    if let Some(a) = r.arbiter.as_mut() {
        a.on_peer_release();
    }
    clear_pointer_sessions(r);
}

/// 强制归还控制权：本机恢复自主 + 通知对端释放 + 清理本机发起的拖拽会话。
fn force_release(r: &mut RouterState) {
    let session = if r.tx_pointer_session != 0 {
        r.tx_pointer_session
    } else {
        r.rx_pointer_session
    };
    let (name, net, drag) = (
        r.settings.name.clone(),
        r.net.clone(),
        r.outgoing_drag.take(),
    );
    force_local_reset(r);
    if let Some(id) = drag {
        if let Some(sender) = &r.file_sender {
            sender.cancel_drag(&id);
        }
        if let Some(net) = &net {
            net.send_ctrl(Message::ctrl(&name, Payload::DragCancel { id }));
        }
    }
    if session != 0 {
        if let Some(net) = net {
            net.send_ctrl(Message::ctrl(&name, Payload::ReleaseControl { session }));
        }
    }
}

/// 控制租约是否超时（纯函数，单测覆盖）。
/// `last_peer_control` 为 None 表示本轮尚未建立控制链（等 ControlReady，
/// 由现有握手看门狗负责）；Some 时超过 timeout 即视为对端控制链失效。
fn lease_expired(last_peer_control: Option<Instant>, now: Instant, timeout: Duration) -> bool {
    last_peer_control.is_some_and(|at| now.duration_since(at) >= timeout)
}

/// UDP 指针通道是否已停滞（纯函数，单测覆盖）。
/// 只有"已握手完成 + 本机确实在持续发移动 + 对端报告超过 2s 没收到指针帧"
/// 三个条件同时成立才算停滞；用户静止不动时不会误判。
fn udp_pointer_stalled(
    tx_pointer_ready: bool,
    tx_last_move_at: Option<Instant>,
    now: Instant,
    pointer_age_ms: u64,
) -> bool {
    tx_pointer_ready
        && tx_last_move_at.is_some_and(|at| now.duration_since(at) <= Duration::from_millis(1500))
        && pointer_age_ms >= 2000
}

/// 单次 tick 的判定（锁在内部持有，动作由调用方在锁外执行）。
fn tick_once(router: &Mutex<RouterState>) -> Vec<Action> {
    let mut r = match router.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    let mut acts = Vec::new();
    let connected = r.net.as_ref().map(|n| n.connected()).unwrap_or(false);
    if !connected {
        if let Some(id) = r.incoming_drag.take() {
            platform::cancel_remote_file_drag(&id);
        }
        if let Some(id) = r.outgoing_drag.take() {
            if let Some(sender) = &r.file_sender {
                sender.cancel_drag(&id);
            }
        }
    }
    // ===== 紧急解锁热键 =====
    // 跨屏期间本机点击/键盘被钩子吞掉、光标又被藏起来时，这是用户唯一不依赖
    // 鼠标的自救入口（Windows: Ctrl+Alt+Shift+R / macOS: Control+Option+Shift+R）。
    // 物理按键不会被注入过滤掉，所以本机键盘随时能触发。
    if platform::take_force_release_request() {
        log::warn!("[EMERGENCY] 紧急解锁热键：强制归还本机控制");
        force_release(&mut r);
        return Vec::new();
    }
    // ===== 看门狗：跨屏握手超时自动回滚（只在网络正常时检查）=====
    // 发起 TakeControl 后对端迟迟不确认（ControlReady 未到），说明对端
    // 没接住（崩溃/卡死/双方抢控）。此时本机光标已隐藏、输入已屏蔽，
    // 若放任不管会永久卡死（只能重启）。超时后自动恢复本机状态并通知
    // 对端释放，保证任何情况下都能自己解锁。断线场景走下面的复位逻辑。
    if connected {
        const TAKE_TIMEOUT: Duration = Duration::from_secs(3);
        let now = Instant::now();
        let watchdog_fired = r.tx_pointer_session != 0
            && !r.tx_pointer_ready
            && r.tx_take_at
                .is_some_and(|at| now.duration_since(at) >= TAKE_TIMEOUT);
        if watchdog_fired {
            log::warn!(
                "[WATCHDOG] 跨屏握手超时 {:.0}s：对端未确认 TakeControl，自动回滚",
                TAKE_TIMEOUT.as_secs_f32()
            );
            force_release(&mut r);
            return Vec::new(); // 本 tick 已回滚，不再产生其他动作
        }
    }
    // ===== 控制租约：跨屏期间双向每秒一次心跳 =====
    // 网络层 Heartbeat 由独立网络线程发送，只能证明 TCP 还活着。对端应用层
    // 卡死（路由/注入线程不再处理消息）或 UDP 指针通道中断时，connected() 仍为
    // true，双方会永久停在「本机输入被吞、光标被隐藏」——即用户说的"两边都控制
    // 不了"。这里的租约由路由线程收发，超时 3s 就强制归还控制，谁都不会卡死。
    let control_session = if r.tx_pointer_session != 0 {
        r.tx_pointer_session
    } else {
        r.rx_pointer_session
    };
    if connected && control_session != 0 {
        const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(1);
        const LEASE_TIMEOUT: Duration = Duration::from_secs(3);
        let now = Instant::now();
        // 只有双方都支持租约时才发心跳：旧版对端收到不认识的 ControlKeepAlive
        // 会在反序列化阶段失败并断开 TCP（serde 没有 other 兜底）。
        if r.peer_supports_lease
            && r.last_keepalive_sent
                .map_or(true, |at| now.duration_since(at) >= KEEPALIVE_INTERVAL)
        {
            r.last_keepalive_sent = Some(now);
            let pointer_age_ms = r
                .rx_last_pointer_at
                .map_or(0, |at| now.duration_since(at).as_millis() as u64);
            let (name, net) = (r.settings.name.clone(), r.net.clone());
            if let Some(net) = net {
                net.send_ctrl(Message::ctrl(
                    &name,
                    Payload::ControlKeepAlive {
                        session: control_session,
                        pointer_age_ms,
                    },
                ));
            }
        }
        // 只有确认对端支持租约（收到过 its ControlKeepAlive）才按超时释放，
        // 兼容未升级的对端。
        if r.peer_supports_lease && lease_expired(r.last_peer_control, now, LEASE_TIMEOUT) {
            log::warn!(
                "[LEASE] 控制租约超时 {:.0}s：对端控制链无响应，强制归还本机控制",
                LEASE_TIMEOUT.as_secs_f32()
            );
            force_release(&mut r);
            return Vec::new();
        }
    }
    let (linked, sink) = r
        .arbiter
        .as_ref()
        .map(|a| (a.linked, a.mode == Mode::Sink))
        .unwrap_or((false, false));
    if !connected {
        acts.clear();
        if linked || sink {
            log::warn!("网络断开，复位跨屏状态");
            force_local_reset(&mut r);
        } else {
            if let Some(a) = r.arbiter.as_mut() {
                a.on_peer_release();
            }
            clear_pointer_sessions(&mut r);
        }
        // 断线后对端能力未知（可能换成未升级版本），下次连接重新确认。
        r.peer_supports_lease = false;
        return Vec::new();
    }
    // 主动补藏：Source 跨屏期间每 25ms 确认一次光标隐藏。
    // 对抗 tao ShowCursor(TRUE) / macOS 移动自动重显，
    // 停手不动时也持续压制（不依赖移动事件）。
    if linked {
        platform::enforce_cursor_hidden();
    }
    if let Some(a) = r.arbiter.as_mut() {
        let (w, h) = platform::screen_size();
        if sink {
            // Sink 侧：注入光标停在入口边（=自己的出口边）→ 返回
            acts.extend(a.on_sink_tick(platform::last_injected_pos(), w, h, Instant::now()));
        } else {
            acts.extend(a.on_tick(Instant::now()));
        }
    }
    acts
}

/// 执行仲裁器动作：发令牌 / 回绕光标 / 转发事件。
fn execute_action(router: &Mutex<RouterState>, action: Action) {
    let (name, net, injector) = {
        let r = match router.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        (r.settings.name.clone(), r.net.clone(), r.injector.clone())
    };
    let Some(net) = net else {
        return;
    };
    match action {
        Action::TakeControl { x, y, src_w, src_h } => {
            let session = next_pointer_session();
            // 只采样一次。捕获到原生文件拖拽后会发送 Esc 结束 Explorer/Finder
            // 的本机拖拽会话，不能在这之后重新查询左键状态决定是否发送。
            let left_button_down = platform::is_left_button_down();
            let drag_paths = if left_button_down {
                platform::take_drag_paths()
            } else {
                Vec::new()
            };
            if !drag_paths.is_empty() {
                // 结束 Explorer/Finder 本机拖拽会话；文件内容已由探针保存，随后走
                // Ruiss 传输。否则本机原始拖拽会一直等待 MouseUp，留下拖拽残影。
                platform::cancel_local_drag();
            }
            let was_sink = {
                let mut r = match router.lock() {
                    Ok(g) => g,
                    Err(e) => e.into_inner(),
                };
                let was_sink = r.rx_pointer_session != 0;
                r.tx_pointer_session = session;
                r.tx_pointer_ready = false;
                r.tx_take_at = Some(Instant::now());
                r.tx_pointer_seq = 0;
                r.pending_pointer_move = None;
                // 从 Sink 反向夺回时，旧接收轮次立即作废。
                r.rx_pointer_session = 0;
                r.rx_pointer_seq = 0;
                // 新一轮的租约从零开始：上一轮的时间戳若留着，本 tick 会立即
                // 判定租约超时，刚跨过去就被弹回。等 ControlReady 再起算。
                r.last_peer_control = None;
                r.last_keepalive_sent = None;
                r.tx_last_move_at = None;
                r.rx_last_pointer_at = None;
                r.udp_stall_strikes = 0;
                was_sink
            };
            // Normal Source crossover has no local injected keyboard state. Only a
            // reverse takeover from Sink needs local target keys released here.
            if was_sink {
                injector.reset_keyboard_state();
            }
            log::info!("发起跨屏 session={session} → TakeControl({x}, {y})");
            // 本机光标"离开"（隐藏），避免双光标；键盘/点击/滚轮被拦截，只转发对端
            platform::hide_cursor();
            platform::set_local_input_blocked(true);
            // 若是从被控（Sink）状态夺回控制权：必须清除 Sink 标记——否则 blocked 与
            // sink 同时为 true，tap 里两个吞移动分支叠加、Source 虚拟位置不生效
            // （2026-08-11 日志实测出现 blocked=true sink=true 组合）。
            platform::set_sink_active(false);
            net.send_ctrl(Message::ctrl(
                &name,
                Payload::TakeControl {
                    session,
                    x,
                    y,
                    src_w,
                    src_h,
                    // 本端支持控制租约，由对端在 ControlReady 里回告它的能力。
                    supports_lease: true,
                },
            ));
            // Only native drag data is transferable; the clipboard may contain unrelated content.
            if !drag_paths.is_empty() {
                let mut r = router.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(sender) = r.file_sender.clone() {
                    let paths = drag_paths
                        .into_iter()
                        .map(std::path::PathBuf::from)
                        .collect();
                    match sender.offer_drag_paths(paths) {
                        Ok(id) => r.outgoing_drag = Some(id),
                        Err(error) => log::error!("[DRAG] unable to start file drag: {error}"),
                    }
                }
            }
        }
        Action::ReleaseControl => {
            injector.reset_keyboard_state();
            let (session, cancelled_drag) = {
                let mut r = match router.lock() {
                    Ok(g) => g,
                    Err(e) => e.into_inner(),
                };
                let session = if r.tx_pointer_session != 0 {
                    r.tx_pointer_session
                } else {
                    r.rx_pointer_session
                };
                // 统一走 clear_pointer_sessions：轮次与控制租约时间戳一起清空，
                // 否则下一轮会拿上一轮的旧时间戳判定超时。
                clear_pointer_sessions(&mut r);
                (session, r.outgoing_drag.take())
            };
            if let Some(id) = cancelled_drag {
                if let Some(sender) = router
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .file_sender
                    .clone()
                {
                    sender.cancel_drag(&id);
                }
                net.send_ctrl(Message::ctrl(&name, Payload::DragCancel { id }));
            }
            log::info!("返回本机 session={session} → ReleaseControl");
            platform::show_cursor();
            platform::set_local_input_blocked(false);
            // 本机作为 Sink 主动返回后，仲裁器已切回 Source；平台输入所有权也必须
            // 同步清零，否则本机点击/滚轮仍会被 Sink 钩子吞掉，直到下一次跨屏。
            platform::set_sink_active(false);
            if session != 0 {
                net.send_ctrl(Message::ctrl(&name, Payload::ReleaseControl { session }));
            }
        }
        Action::Warp { x, y } => {
            log::debug!("光标回绕 → ({x}, {y})");
            // Mac 端回绕到避开 Dock/菜单栏的安全点；Windows 端为 no-op，
            // 隐藏光标留在出口边并改走 Raw Input 相对移动。
            platform::warp_cursor_cross(x, y);
        }
        Action::Forward(payload) => match payload {
            Payload::MouseMove { x, y, .. } => {
                let (w, h) = platform::screen_size();
                forward_pointer_move(
                    router,
                    Payload::MouseMove {
                        x,
                        y,
                        src_w: w as u32,
                        src_h: h as u32,
                    },
                );
            }
            Payload::MouseMoveRelative { dx, dy } => {
                forward_pointer_move(router, Payload::MouseMoveRelative { dx, dy });
            }
            // Key/button up must never be silently dropped, otherwise the target can be
            // left with a stuck modifier or mouse button. Use the reliable control lane.
            event @ (Payload::Key { .. }
            | Payload::MouseButton { .. }
            | Payload::Shortcut { .. }) => {
                net.send_ctrl(Message::event(&name, event));
            }
            other => net.send(Message::event(&name, other)),
        },
        Action::None => {}
    }
}

/// 网络路由任务：对端消息 → 令牌处理 / 注入。
async fn run_incoming_router(
    mut incoming: tokio::sync::mpsc::Receiver<Message>,
    router: Arc<Mutex<RouterState>>,
    injector: Arc<platform::InputInjector>,
    app: tauri::AppHandle,
) {
    // 罗技注入键转换状态（Mac 被控端）：Ctrl/Shift 是否待定按下、是否正在吞后续事件。
    // 只在 macOS 分支使用，非 macOS 构建连声明都不生成（否则会报未使用/不必要 mut 警告）。
    #[cfg(target_os = "macos")]
    let mut ctrl_held = false;
    #[cfg(target_os = "macos")]
    let mut shift_held = false;
    #[cfg(target_os = "macos")]
    let mut swallow_until_ctrl_up = false;
    let mut images = clipboard::image::ImageReceiver::default();
    while let Some(msg) = incoming.recv().await {
        // 外部暂停期间：对端剪贴板内容在路由层整条丢弃（收、发双向都要停）。
        if msg.payload.is_clipboard_sync() {
            let paused = router
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clipboard_paused;
            if paused {
                // 不打印内容：暂停期间用户可能复制密码等敏感文本，日志只留事件。
                log::info!("[CLIPBOARD] 剪贴板同步已暂停，丢弃对端剪贴板消息");
                continue;
            }
        }
        match &msg.payload {
            Payload::Heartbeat { app_version, .. } => {
                let (resend_pause, net, name) = {
                    let mut r = router.lock().unwrap_or_else(|e| e.into_inner());
                    // 本次连接上的第一个心跳（relink 时 peer_app_version 已清空）：
                    // 本机若仍处于暂停，就把暂停状态重新通知对端（防对端重启后丢状态）。
                    let first_on_connection = r.peer_app_version.is_none();
                    r.peer_app_version = app_version.clone();
                    (
                        first_on_connection && r.clipboard_paused,
                        r.net.clone(),
                        local_device_name(&r.settings.name),
                    )
                };
                if resend_pause {
                    if let Some(net) = net {
                        log::info!("[CLIPBOARD] 对端连上时本机处于暂停，重新通知对端暂停");
                        net.send_ctrl(Message::ctrl(
                            &name,
                            Payload::ClipboardPause {
                                on: true,
                                ack: false,
                            },
                        ));
                    }
                }
            }
            Payload::ControlKeepAlive {
                session,
                pointer_age_ms,
            } => {
                let mut r = router.lock().unwrap_or_else(|e| e.into_inner());
                // 收到租约心跳即证明对端版本支持：此后才启用租约超时。
                r.peer_supports_lease = true;
                if r.tx_pointer_session == *session || r.rx_pointer_session == *session {
                    let now = Instant::now();
                    r.last_peer_control = Some(now);
                    // Source 侧：对端报告指针帧已很久没到，而本机确实在发移动 →
                    // UDP 通道中断（TCP 仍活）。连续两次确认才释放，避免瞬时抖动。
                    let stalled = udp_pointer_stalled(
                        r.tx_pointer_ready,
                        r.tx_last_move_at,
                        now,
                        *pointer_age_ms,
                    );
                    if stalled {
                        r.udp_stall_strikes = r.udp_stall_strikes.saturating_add(1);
                    } else {
                        r.udp_stall_strikes = 0;
                    }
                    if r.udp_stall_strikes >= 2 {
                        log::warn!(
                            "[LEASE] UDP 指针通道停滞 {}ms（TCP 仍连接），强制归还本机控制",
                            pointer_age_ms
                        );
                        force_release(&mut r);
                    }
                }
            }
            Payload::TakeControl {
                session,
                x,
                y,
                src_w,
                src_h,
                supports_lease,
            } => {
                injector.reset_keyboard_state();
                // 被接管：本机系统光标保持可见——对端注入的事件移动的就是
                // 这个系统光标，隐藏它会导致"被控但找不到鼠标"；本机输入恢复原样
                platform::show_cursor();
                platform::set_local_input_blocked(false);
                // 标记本机为被控端（Sink）：吞掉本机 MouseMove，光标只跟对端注入走（防双鼠标）
                platform::set_sink_active(true);
                let (entry, ack_name, ack_net) = {
                    let mut r = match router.lock() {
                        Ok(g) => g,
                        Err(e) => e.into_inner(),
                    };
                    // 新轮次生效时，任何旧 Source/UDP 状态立即作废。
                    r.tx_pointer_session = 0;
                    r.tx_pointer_ready = false;
                    r.tx_take_at = None;
                    r.tx_pointer_seq = 0;
                    r.pending_pointer_move = None;
                    r.rx_pointer_session = *session;
                    r.rx_pointer_seq = 0;
                    // 对端在 TakeControl 里声明支持租约才启用，否则一律不发心跳，
                    // 避免旧版对端因未知消息类型断开连接。
                    r.peer_supports_lease = *supports_lease;
                    // 被控端从现在起按 1s 发租约；本机没有对端控制消息的历史，
                    // 从接收时刻起算，避免刚接管就被判超时。
                    r.last_peer_control = Some(Instant::now());
                    r.last_keepalive_sent = None;
                    r.rx_last_pointer_at = None;
                    r.udp_stall_strikes = 0;
                    let entry = r.arbiter.as_mut().and_then(|a| a.on_peer_take(*x, *y));
                    (entry, r.settings.name.clone(), r.net.clone())
                };
                if let Some((ix, iy)) = entry {
                    log::info!("对端接管 session={session} → 注入入口 ({ix}, {iy})");
                    let (tw, th) = platform::screen_size();
                    let (mx, my) = crate::core::geometry::map_coords(
                        ix, iy, *src_w, *src_h, tw as u32, th as u32,
                    );
                    injector.inject(Payload::MouseMove {
                        x: mx,
                        y: my,
                        src_w: tw as u32,
                        src_h: th as u32,
                    });
                    // 入口注入和 Sink 状态已经完成，之后才允许 Source 发本轮 UDP。
                    if let Some(net) = ack_net {
                        net.send_ctrl(Message::ctrl(
                            &ack_name,
                            Payload::ControlReady {
                                session: *session,
                                supports_lease: true,
                            },
                        ));
                    }
                }
            }
            Payload::ControlReady {
                session,
                supports_lease,
            } => {
                {
                    let mut r = match router.lock() {
                        Ok(g) => g,
                        Err(e) => e.into_inner(),
                    };
                    if r.tx_pointer_session == *session {
                        log::info!("对端已准备好 session={session}，开始发送 UDP 指针帧");
                        // 对端在 ControlReady 里声明支持租约才启用租约与心跳。
                        r.peer_supports_lease = *supports_lease;
                        r.tx_take_at = None;
                        // 必须先把确认前缓存的帧排进 UDP 队列，再开放新帧；否则
                        // 捕获线程可能抢先发送 seq=1，随后旧缓存以 seq=2 覆盖新位置。
                        if let Some(pending) = r.pending_pointer_move.take() {
                            r.tx_pointer_seq = r.tx_pointer_seq.saturating_add(1);
                            if let (Some(net), Some(frame)) = (
                                r.net.clone(),
                                make_pointer_frame(r.tx_pointer_session, r.tx_pointer_seq, pending),
                            ) {
                                net.send_pointer(frame);
                            }
                        }
                        r.tx_pointer_ready = true;
                        // 对端确认接管：控制链接通，租约从此刻起算。
                        r.last_peer_control = Some(Instant::now());
                        r.last_keepalive_sent = None;
                        r.udp_stall_strikes = 0;
                    }
                }
            }
            Payload::ReleaseControl { session } => {
                let accepted = {
                    let mut r = match router.lock() {
                        Ok(g) => g,
                        Err(e) => e.into_inner(),
                    };
                    let accepted =
                        r.tx_pointer_session == *session || r.rx_pointer_session == *session;
                    if accepted {
                        // 控制租约时间戳与轮次一起清空，避免下一轮拿旧时间戳判超时。
                        clear_pointer_sessions(&mut r);
                    }
                    accepted
                };
                if !accepted {
                    log::debug!("忽略旧轮次 ReleaseControl session={session}");
                    continue;
                }
                log::info!("对端归还控制 session={session}");
                injector.reset_keyboard_state();
                platform::show_cursor();
                platform::set_local_input_blocked(false);
                platform::set_sink_active(false);
                let mut r = match router.lock() {
                    Ok(g) => g,
                    Err(e) => e.into_inner(),
                };
                if let Some(a) = r.arbiter.as_mut() {
                    a.on_peer_release();
                    // 返回后光标回到出口边内侧（跨屏时被 warp 到了对侧，
                    // 不 warp 回来鼠标会从屏幕另一头出现）
                    let (w, h) = platform::screen_size();
                    if let Some((_, exit_y)) = a.exit_pos() {
                        let (wx, wy) = match a.exit_edge() {
                            crate::core::geometry::Edge::Right => (w - 2, exit_y),
                            crate::core::geometry::Edge::Left => (1, exit_y),
                            _ => (w / 2, h / 2),
                        };
                        platform::warp_cursor(wx, wy.clamp(0, h - 1));
                    }
                }
            }
            Payload::PointerMove {
                session,
                seq,
                x,
                y,
                src_w,
                src_h,
            } => {
                let accepted = {
                    let mut r = match router.lock() {
                        Ok(g) => g,
                        Err(e) => e.into_inner(),
                    };
                    let sink = r
                        .arbiter
                        .as_ref()
                        .map(|a| a.mode == Mode::Sink)
                        .unwrap_or(false);
                    let active_session = r.rx_pointer_session;
                    let accepted = sink
                        && accept_pointer_sequence(
                            active_session,
                            &mut r.rx_pointer_seq,
                            *session,
                            *seq,
                        );
                    if accepted {
                        // 供租约心跳上报"距上一帧多久"，Source 据此判断 UDP 断流。
                        r.rx_last_pointer_at = Some(Instant::now());
                    }
                    accepted
                };
                if accepted {
                    let (tw, th) = platform::screen_size();
                    let (mx, my) = crate::core::geometry::map_coords(
                        *x, *y, *src_w, *src_h, tw as u32, th as u32,
                    );
                    injector.inject(Payload::MouseMove {
                        x: mx,
                        y: my,
                        src_w: tw as u32,
                        src_h: th as u32,
                    });
                } else {
                    log::debug!("丢弃非当前/乱序绝对指针帧 session={session} seq={seq}");
                }
            }
            Payload::PointerMoveRelative {
                session,
                seq,
                dx,
                dy,
            } => {
                let accepted = {
                    let mut r = match router.lock() {
                        Ok(g) => g,
                        Err(e) => e.into_inner(),
                    };
                    let sink = r
                        .arbiter
                        .as_ref()
                        .map(|a| a.mode == Mode::Sink)
                        .unwrap_or(false);
                    let active_session = r.rx_pointer_session;
                    let accepted = sink
                        && accept_pointer_sequence(
                            active_session,
                            &mut r.rx_pointer_seq,
                            *session,
                            *seq,
                        );
                    if accepted {
                        r.rx_last_pointer_at = Some(Instant::now());
                    }
                    accepted
                };
                if accepted {
                    injector.inject(Payload::MouseMoveRelative { dx: *dx, dy: *dy });
                } else {
                    log::debug!("丢弃非当前/乱序相对指针帧 session={session} seq={seq}");
                }
            }
            Payload::DragStart { id, roots } => {
                let (net, name) = {
                    let mut r = router.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(previous) = r.incoming_drag.replace(id.clone()) {
                        platform::cancel_remote_file_drag(&previous);
                    }
                    (r.net.clone(), r.settings.name.clone())
                };
                if let Some(net) = net {
                    let drag_id = id.clone();
                    let callback_net = net.clone();
                    let callback_name = name.clone();
                    let callback =
                        Arc::new(move |event: platform::RemoteFileDragEvent| match event {
                            platform::RemoteFileDragEvent::DataRequested(_) => {
                                callback_net.send_ctrl(Message::ctrl(
                                    &callback_name,
                                    Payload::DragCommit {
                                        id: drag_id.clone(),
                                    },
                                ));
                            }
                            platform::RemoteFileDragEvent::Cancelled(_) => {
                                callback_net.send_ctrl(Message::ctrl(
                                    &callback_name,
                                    Payload::DragCancel {
                                        id: drag_id.clone(),
                                    },
                                ));
                            }
                        });
                    if let Err(error) =
                        platform::start_remote_file_drag(id.clone(), roots.clone(), callback)
                    {
                        router
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .incoming_drag = None;
                        log::error!("[DRAG] unable to start target drag {id}: {error}");
                        net.send_ctrl(Message::ctrl(&name, Payload::DragCancel { id: id.clone() }));
                    }
                }
            }
            Payload::ClipboardText { .. }
            | Payload::ClipboardImage { .. }
            | Payload::ClipboardClear
            | Payload::ClipboardFiles { .. } => {
                let (receiver, net, name) = {
                    let r = router.lock().unwrap_or_else(|e| e.into_inner());
                    (
                        r.file_receiver.clone(),
                        r.net.clone(),
                        r.settings.name.clone(),
                    )
                };
                images.clear();
                if let (Some(receiver), Some(net)) = (receiver, net) {
                    clipboard::handle_remote(&msg.payload, &receiver, &net, &name);
                }
            }
            Payload::ClipboardImageStart { id, size } => {
                let receiver = router
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .file_receiver
                    .clone();
                if let Some(receiver) = receiver {
                    if receiver.begin_clipboard_revision(id) {
                        platform::clipboard_clear();
                        if let Err(error) = images.start(id, *size) {
                            log::error!("[CLIPBOARD] {error}");
                        }
                    }
                }
            }
            Payload::ClipboardImageChunk { id, seq, data } => {
                if let Err(error) = images.chunk(id, *seq, data) {
                    log::error!("[CLIPBOARD] {error}");
                }
            }
            Payload::ClipboardImageEnd { id } => {
                if let Some(png) = images.finish(id) {
                    let receiver = router
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .file_receiver
                        .clone();
                    if receiver.is_some_and(|r| r.is_current_clipboard_revision(id)) {
                        platform::clipboard_write_image(&png);
                    }
                }
            }

            Payload::ClipboardFileRequest { id } => {
                // 本机是源端：对端粘贴了 offer，现在开始真正传输。
                if let Some(sender) = router
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .file_sender
                    .clone()
                {
                    if let Err(error) = sender.request_clipboard_files(id) {
                        log::warn!("[CLIPBOARD] 懒粘贴请求已失效: {error}");
                    }
                }
            }
            Payload::ClipboardPause { on, ack } => {
                // 外部暂停/恢复剪贴板同步：本机立即生效；首次请求还要回 ack 给发起端。
                let (net, name, should_ack) = {
                    let mut r = router.lock().unwrap_or_else(|e| e.into_inner());
                    r.clipboard_paused = *on;
                    r.peer_clipboard_paused = Some(*on);
                    if *ack {
                        r.clipboard_pause_ack_seq = r.clipboard_pause_ack_seq.wrapping_add(1);
                    }
                    (r.net.clone(), local_device_name(&r.settings.name), !*ack)
                };
                apply_clipboard_runtime(&router);
                if should_ack {
                    if let Some(net) = net {
                        net.send_ctrl(Message::ctrl(
                            &name,
                            Payload::ClipboardPause {
                                on: *on,
                                ack: true,
                            },
                        ));
                    }
                }
                log::info!(
                    "[CLIPBOARD] 对端{}剪贴板同步（on={on}）",
                    if *ack {
                        if *on { "确认暂停" } else { "确认恢复" }
                    } else if *on {
                        "请求暂停"
                    } else {
                        "请求恢复"
                    }
                );
            }
            Payload::DragOffer {
                drag,
                has_text,
                has_image,
                has_files: _,
            } => {
                // 文字/图片拖拽：剪贴板内容随后到达写入，延迟注入粘贴
                // 文件拖拽：标记下一批文件，待校验完成、整批路径写入剪贴板后再粘贴。
                if *drag && (*has_text || *has_image) {
                    let inj = injector.clone();
                    tauri::async_runtime::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        inject_paste(&inj);
                    });
                }
            }
            Payload::MouseMove { .. } | Payload::MouseMoveRelative { .. } => {
                // 网络移动必须带 session/seq；拒绝无轮次帧，避免旧版本或残留包
                // 绕过握手参与当前接管。
                log::debug!("丢弃无跨屏轮次的指针帧: {:?}", msg.payload);
            }
            _ => {
                let sink = {
                    let r = match router.lock() {
                        Ok(g) => g,
                        Err(e) => e.into_inner(),
                    };
                    r.arbiter
                        .as_ref()
                        .map(|a| a.mode == Mode::Sink)
                        .unwrap_or(false)
                };
                if sink {
                    // 调试显示：把对端发来的按键/快捷键实时推给 GUI（排查罗技等软件重映射）
                    if let Some(text) = debug_payload_text(&msg.payload) {
                        log::info!("[DEBUG-INPUT] {text}");
                        let _ = app.emit("debug-input", serde_json::json!({ "text": text }));
                    }
                    // 罗技注入键转换（Mac 被控端）：浏览器非全屏时 Ctrl+Tab→后退、Ctrl+W→前进
                    #[cfg(target_os = "macos")]
                    let handled = handle_sink_key_conversion(
                        &msg.payload,
                        &router,
                        &injector,
                        &mut ctrl_held,
                        &mut shift_held,
                        &mut swallow_until_ctrl_up,
                    );
                    #[cfg(not(target_os = "macos"))]
                    let handled = false;
                    if !handled {
                        injector.inject(msg.payload.clone());
                    }
                } else {
                    log::debug!("忽略对端事件（本机 Source）: {:?}", msg.payload);
                }
            }
        }
    }
    log::info!("网络路由任务结束");
}

/// 把对端发来的按键类事件转成可读文本（GUI 调试面板显示用）。
fn debug_payload_text(p: &Payload) -> Option<String> {
    match p {
        Payload::Key { key, down, .. } => Some(format!(
            "按键 {} {}",
            key_display(*key),
            if *down { "按下" } else { "抬起" }
        )),
        Payload::Shortcut { shortcut } => Some(format!("快捷键 {}", shortcut_display(shortcut))),
        Payload::MouseButton { button, down } => Some(format!(
            "鼠标按钮 {} {}",
            button,
            if *down { "按下" } else { "抬起" }
        )),
        _ => None,
    }
}

/// Key → 可读名（Digit1 → "1"，其余用枚举名）。
fn key_display(key: Key) -> String {
    let name = format!("{:?}", key);
    name.strip_prefix("Digit")
        .map(str::to_string)
        .unwrap_or(name)
}

/// NativeShortcut → "Cmd+1" 形式的可读文本。
fn shortcut_display(s: &NativeShortcut) -> String {
    let mut parts: Vec<String> = Vec::new();
    if s.modifiers.super_key {
        parts.push("Cmd".into());
    }
    if s.modifiers.ctrl {
        parts.push("Ctrl".into());
    }
    if s.modifiers.alt {
        parts.push("Alt".into());
    }
    if s.modifiers.shift {
        parts.push("Shift".into());
    }
    parts.push(key_display(s.key));
    parts.join("+")
}

/// Mac 被控端收到罗技注入的 Ctrl+Tab / Ctrl+W 组合时的转换：
/// - 浏览器非全屏：转成用户设置的后退/前进快捷键（罗技把侧键重映射成了切标签/关标签）
/// - 浏览器全屏：认罗技信号，原样注入
/// 返回 true 表示已处理（吞掉或已注入），false 表示调用方应正常注入。
#[cfg(target_os = "macos")]
fn handle_sink_key_conversion(
    payload: &Payload,
    router: &Arc<Mutex<RouterState>>,
    injector: &platform::InputInjector,
    ctrl_held: &mut bool,
    shift_held: &mut bool,
    swallow_until_ctrl_up: &mut bool,
) -> bool {
    let Payload::Key { key, down, .. } = payload else {
        return false;
    };

    // 转换后：吞掉 Tab up / Ctrl up，直到 Ctrl 抬起
    if *swallow_until_ctrl_up {
        if *key == Key::Ctrl && !*down {
            *swallow_until_ctrl_up = false;
        }
        return true;
    }

    match key {
        // Ctrl 按下：先缓存，等下一个键决定是组合还是普通
        Key::Ctrl if *down => {
            *ctrl_held = true;
            true // 吞掉 Ctrl down（稍后补或丢弃）
        }
        // Ctrl 抬起：若之前缓存了 Ctrl down 但没转换（单独 Ctrl），吞掉；否则正常
        Key::Ctrl if !*down => {
            if *ctrl_held {
                *ctrl_held = false;
                return true; // down 没注入，up 也吞，避免 Mac 上 Ctrl 卡住
            }
            false
        }
        // Shift 按下：缓存，等组合判定（Ctrl+Shift+Tab → 切换桌面）
        Key::Shift if *down => {
            *shift_held = true;
            true
        }
        // Shift 抬起：若之前缓存了 Shift down，吞掉（与 down 配对）
        Key::Shift if !*down => {
            if *shift_held {
                *shift_held = false;
                return true;
            }
            false
        }
        Key::Tab | Key::W if *down && *ctrl_held => {
            *ctrl_held = false;
            let desktop_switch = *key == Key::Tab && *shift_held;
            *shift_held = false;
            if !platform::frontmost_browser_fullscreen() {
                if *key == Key::Tab {
                    // 滚轮/标签键两个方向 → 切换桌面：
                    // Ctrl+Tab（无 Shift）→ Control+→（下一个桌面）
                    // Ctrl+Shift+Tab → Control+←（上一个桌面）
                    let arrow = if desktop_switch {
                        Key::ArrowLeft
                    } else {
                        Key::ArrowRight
                    };
                    let combo = if desktop_switch {
                        "Ctrl+Shift+Tab"
                    } else {
                        "Ctrl+Tab"
                    };
                    let target = if desktop_switch {
                        "Control+←"
                    } else {
                        "Control+→"
                    };
                    let shortcut = NativeShortcut {
                        key: arrow,
                        modifiers: ModifierState {
                            ctrl: true,
                            ..Default::default()
                        },
                    };
                    log::info!("[DEBUG-INPUT] 转换 {combo} → {target}（切换桌面）");
                    injector.inject(Payload::Shortcut { shortcut });
                    *swallow_until_ctrl_up = true;
                    return true;
                }
                // 非全屏：Ctrl+W → 用户设置的前进快捷键
                let r = router.lock().unwrap_or_else(|e| e.into_inner());
                let source = r.settings.mouse_forward_shortcut;
                if let Some(src) = source {
                    let target = translate_windows_shortcut_to_mac(src.modifiers, src.key);
                    let shortcut = NativeShortcut {
                        key: target.key,
                        modifiers: target.modifiers,
                    };
                    log::info!(
                        "[DEBUG-INPUT] 转换 Ctrl+{} → {}",
                        if *key == Key::Tab { "Tab" } else { "W" },
                        shortcut_display(&shortcut)
                    );
                    injector.inject(Payload::Shortcut { shortcut });
                }
                *swallow_until_ctrl_up = true;
                true // 吞掉 Tab/W down
            } else {
                // 全屏：认罗技信号，补注入缓存的 Ctrl（+Shift）再原样注入当前键
                injector.inject(Payload::Key {
                    key: Key::Ctrl,
                    scan: 0,
                    extended: false,
                    down: true,
                });
                if desktop_switch {
                    injector.inject(Payload::Key {
                        key: Key::Shift,
                        scan: 0,
                        extended: false,
                        down: true,
                    });
                }
                false // 当前 Tab/W 交给调用方注入
            }
        }
        // 其他键：若是 Ctrl 组合的后续键（如 Ctrl+C），补注入 Ctrl（+Shift）再正常注入
        _ if *down && *ctrl_held => {
            *ctrl_held = false;
            injector.inject(Payload::Key {
                key: Key::Ctrl,
                scan: 0,
                extended: false,
                down: true,
            });
            if *shift_held {
                *shift_held = false;
                injector.inject(Payload::Key {
                    key: Key::Shift,
                    scan: 0,
                    extended: false,
                    down: true,
                });
            }
            false
        }
        _ => false,
    }
}

/// 注入"粘贴"组合键：本机是 Mac 用 Command+V，Windows 用 Ctrl+V。
/// 跨屏拖拽文字/图片到对端后，对端在光标处自动粘贴。
fn inject_paste(injector: &platform::InputInjector) {
    // InputInjector consumes the peer/source-side semantic key and performs the
    // Ctrl↔Command mapping. Feed the opposite key to obtain the native target modifier.
    let mod_key = if platform::TARGET_IS_MAC {
        Key::Ctrl
    } else {
        Key::Super
    };
    injector.inject(Payload::Key {
        key: mod_key,
        scan: 0,
        extended: false,
        down: true,
    });
    injector.inject(Payload::Key {
        key: Key::V,
        scan: 0,
        extended: false,
        down: true,
    });
    injector.inject(Payload::Key {
        key: Key::V,
        scan: 0,
        extended: false,
        down: false,
    });
    injector.inject(Payload::Key {
        key: mod_key,
        scan: 0,
        extended: false,
        down: false,
    });
}

/// 按当前设置（重）配置网络与仲裁器。
async fn apply_link_config(
    router: &Arc<Mutex<RouterState>>,
    _app: &AppHandle,
) -> Result<(), String> {
    let (peer_ip, layout, name, cross_enabled, clip_enabled, clip_paused) = {
        let r = match router.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        (
            r.settings.peer_ip.trim().to_string(),
            r.settings.layout.clone(),
            r.settings.name.trim().to_string(),
            r.settings.cross_screen_enabled,
            r.settings.clipboard_enabled,
            r.clipboard_paused,
        )
    };
    let injector = {
        let r = match router.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        r.injector.clone()
    };
    injector.reset_keyboard_state();
    platform::show_cursor();
    platform::set_local_input_blocked(false);
    platform::set_sink_active(false);
    // 停旧引擎
    {
        let mut r = match router.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        r.engine = None; // Drop → 任务中止
        r.net = None;
        r.arbiter = None;
        r.clipboard = None; // Drop → 停止剪贴板监听
        r.file_sender = None;
        r.tx_pointer_session = 0;
        r.tx_pointer_ready = false;
        r.tx_take_at = None;
        r.tx_pointer_seq = 0;
        r.pending_pointer_move = None;
        r.rx_pointer_session = 0;
        r.rx_pointer_seq = 0;
    }
    if peer_ip.is_empty() {
        log::info!("未配置对端 IP，网络关闭");
        return Ok(());
    }

    let layout = if layout == "left" {
        Layout::PeerLeft
    } else {
        Layout::PeerRight
    };
    let name = if name.is_empty() {
        "ruiss".to_string()
    } else {
        name
    };
    let cfg = net::PeerConfig::new(peer_ip.clone());
    let start = net::NetEngine::start(name.clone(), cfg)
        .await
        .map_err(|e| format!("网络启动失败: {e}"))?;
    let handle = start.handle.clone();
    let injector = {
        let r = match router.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        r.injector.clone()
    };
    {
        let mut r = match router.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        r.engine = Some(start.engine);
        r.net = Some(handle.clone());
        r.peer_app_version = None;
        r.peer_clipboard_paused = None;
        // 跨屏开关关闭时不建仲裁器（事件不再触发跨屏），网络保持连接
        r.arbiter = if cross_enabled {
            Some(Arbiter::new(layout))
        } else {
            None
        };
        // 文件发送器（GUI 手动发送 + 拖拽使用；复制文件不会立即传输）
        let file_sender =
            file_transfer::FileSender::new(handle.clone(), name.clone(), _app.clone());
        r.file_sender = Some(file_sender.clone());
        // 剪贴板同步：监听本机剪贴板变化发对端；剪贴板开关关闭或外部暂停时不启动
        if clipboard_should_run(clip_enabled, clip_paused) {
            let receiver = r
                .file_receiver
                .clone()
                .expect("file receiver must exist before clipboard sync");
            let clip = clipboard::ClipboardSync::start(
                name.clone(),
                handle.clone(),
                file_sender.clone(),
                receiver,
            );
            r.clipboard = Some(clip);
        }
    }
    tauri::async_runtime::spawn(run_incoming_router(
        start.incoming,
        router.clone(),
        injector,
        _app.clone(),
    ));
    tauri::async_runtime::spawn(run_file_router(start.file_incoming, router.clone()));
    log::info!(
        "网络已启动：对端 {peer_ip}（跨屏{}，剪贴板{}）",
        if cross_enabled { "开启" } else { "已关闭" },
        if !clip_enabled {
            "已关闭"
        } else if clip_paused {
            "已暂停"
        } else {
            "开启"
        }
    );
    Ok(())
}

/// 本机剪贴板监听是否应该运行：外部暂停优先于设置；恢复后只看设置
/// （原本 clipboardEnabled=false 的恢复后仍保持关，不会被外部暂停/恢复打开）。
fn clipboard_should_run(clipboard_enabled: bool, paused: bool) -> bool {
    clipboard_enabled && !paused
}

/// 本机机器名（消息 from 字段）：空名回退 "ruiss"（与 apply_link_config 一致）。
fn local_device_name(raw: &str) -> String {
    let name = raw.trim();
    if name.is_empty() {
        "ruiss".to_string()
    } else {
        name.to_string()
    }
}

/// 按当前设置与外部暂停状态启动/停止本机剪贴板监听（不重启网络）。
/// 恢复时只看 settings.clipboard_enabled：原本开关关闭的恢复后仍保持关。
fn apply_clipboard_runtime(router: &Arc<Mutex<RouterState>>) {
    let mut r = match router.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    let should_run = clipboard_should_run(r.settings.clipboard_enabled, r.clipboard_paused);
    if !should_run {
        if r.clipboard.take().is_some() {
            log::info!(
                "[CLIPBOARD] 本机剪贴板监听已停止（{}）",
                if r.clipboard_paused {
                    "外部暂停"
                } else {
                    "设置关闭"
                }
            );
        }
        return;
    }
    if r.clipboard.is_some() {
        return;
    }
    let (Some(net), Some(file_sender), Some(receiver)) = (
        r.net.clone(),
        r.file_sender.clone(),
        r.file_receiver.clone(),
    ) else {
        log::warn!("[CLIPBOARD] 网络或文件通道未就绪，暂不启动剪贴板监听");
        return;
    };
    let name = local_device_name(&r.settings.name);
    r.clipboard = Some(clipboard::ClipboardSync::start(
        name,
        net,
        file_sender,
        receiver,
    ));
    log::info!("[CLIPBOARD] 本机剪贴板监听已启动（发送对端）");
}

// ======================== 设置（持久化到 app_data_dir/settings.json）=======================

#[derive(serde::Serialize, serde::Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct Settings {
    /// 本机名字
    name: String,
    /// 对方 IP
    peer_ip: String,
    /// 屏幕布局：left / right（对方在我哪边）
    layout: String,
    /// 跨屏共享开关（默认开启；关闭后不再触发跨屏，网络保持连接）
    #[serde(default = "default_true")]
    cross_screen_enabled: bool,
    /// 剪贴板共享开关
    #[serde(default)]
    clipboard_enabled: bool,
    /// 开机自启
    autostart: bool,
    /// Windows 鼠标按键绑定，按 Windows 源键盘语义记录；发送前使用与普通键盘
    /// 相同的规则翻译到 Mac。None 表示禁用。
    #[serde(default = "default_mouse_back_shortcut")]
    mouse_back_shortcut: Option<NativeShortcut>,
    #[serde(default = "default_mouse_forward_shortcut")]
    mouse_forward_shortcut: Option<NativeShortcut>,
    #[serde(default = "default_mouse_middle_shortcut")]
    mouse_middle_shortcut: Option<NativeShortcut>,
    /// 文件接收目录。空字符串表示系统下载目录。
    #[serde(default)]
    receive_dir: String,
}

async fn run_file_router(
    mut incoming: tokio::sync::mpsc::Receiver<Message>,
    router: Arc<Mutex<RouterState>>,
) {
    while let Some(msg) = incoming.recv().await {
        let (receiver, sender, net, name) = {
            let r = match router.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            (
                r.file_receiver.clone(),
                r.file_sender.clone(),
                r.net.clone(),
                r.settings.name.clone(),
            )
        };
        match &msg.payload {
            Payload::FileBatchReady { .. }
            | Payload::FileReady { .. }
            | Payload::FileResult { .. }
            | Payload::FileBatchResult { .. } => {
                if let Some(sender) = sender {
                    sender.handle_result(&msg.payload);
                }
            }
            Payload::DragCommit { id } => {
                let sender = {
                    let mut r = router.lock().unwrap_or_else(|e| e.into_inner());
                    if r.outgoing_drag.as_deref() == Some(id) {
                        r.outgoing_drag = None;
                        r.file_sender.clone()
                    } else {
                        None
                    }
                };
                if let Some(sender) = sender {
                    if let Err(error) = sender.commit_drag(id) {
                        log::error!("[DRAG] unable to commit drag {id}: {error}");
                    }
                }
            }
            Payload::DragCancel { id } => {
                platform::cancel_remote_file_drag(id);
                let sender = {
                    let mut r = router.lock().unwrap_or_else(|e| e.into_inner());
                    if r.incoming_drag.as_deref() == Some(id) {
                        r.incoming_drag = None;
                    }
                    if r.outgoing_drag.as_deref() == Some(id) {
                        r.outgoing_drag = None;
                    }
                    r.file_sender.clone()
                };
                if let Some(sender) = sender {
                    sender.cancel_drag(id);
                }
            }
            _ => {
                if let Some(receiver) = receiver {
                    let responses = receiver.handle(&msg.payload);
                    let should_drop = responses.iter().any(|response| {
                        matches!(
                            response,
                            Payload::FileBatchResult {
                                ok: true,
                                drop_at_cursor: true,
                                ..
                            }
                        )
                    });
                    for response in responses {
                        if let Some(net) = &net {
                            net.send_ctrl(Message::clipboard(&name, response));
                        }
                    }
                    if should_drop {
                        let injector = {
                            let r = match router.lock() {
                                Ok(g) => g,
                                Err(e) => e.into_inner(),
                            };
                            r.injector.clone()
                        };
                        tauri::async_runtime::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(120)).await;
                            inject_paste(&injector);
                        });
                    }
                }
            }
        }
    }
}

fn default_true() -> bool {
    true
}

fn control_shortcut(key: Key) -> Option<NativeShortcut> {
    Some(NativeShortcut {
        key,
        modifiers: ModifierState {
            ctrl: true,
            ..Default::default()
        },
    })
}

fn default_mouse_back_shortcut() -> Option<NativeShortcut> {
    control_shortcut(Key::Digit1)
}

fn default_mouse_forward_shortcut() -> Option<NativeShortcut> {
    control_shortcut(Key::Digit2)
}

fn default_mouse_middle_shortcut() -> Option<NativeShortcut> {
    control_shortcut(Key::Digit3)
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            name: String::new(),
            peer_ip: String::new(),
            layout: "right".into(),
            cross_screen_enabled: true,
            clipboard_enabled: false,
            autostart: false,
            mouse_back_shortcut: default_mouse_back_shortcut(),
            mouse_forward_shortcut: default_mouse_forward_shortcut(),
            mouse_middle_shortcut: default_mouse_middle_shortcut(),
            receive_dir: String::new(),
        }
    }
}

fn settings_path(app: &tauri::AppHandle) -> Result<std::path::PathBuf, String> {
    // 单机双实例自测：RUISS_CONFIG_FILE 指定独立配置文件，避免两实例互相覆盖设置
    if let Ok(p) = std::env::var("RUISS_CONFIG_FILE") {
        return Ok(std::path::PathBuf::from(p));
    }
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir.join("settings.json"))
}

fn load_settings(app: &tauri::AppHandle) -> Settings {
    let Ok(path) = settings_path(app) else {
        return Settings::default();
    };
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

#[tauri::command]
fn get_settings(app: tauri::AppHandle) -> Settings {
    load_settings(&app)
}

#[tauri::command]
async fn save_settings(
    app: tauri::AppHandle,
    state: State<'_, Arc<Mutex<RouterState>>>,
    settings: Settings,
) -> Result<(), String> {
    let needs_relink = {
        let r = state.inner().lock().map_err(|e| e.to_string())?;
        r.settings.peer_ip != settings.peer_ip
            || r.settings.layout != settings.layout
            || r.settings.name != settings.name
            || r.settings.cross_screen_enabled != settings.cross_screen_enabled
            || r.settings.clipboard_enabled != settings.clipboard_enabled
    };
    let autostart_changed = {
        let r = state.inner().lock().map_err(|e| e.to_string())?;
        r.settings.autostart != settings.autostart
    };
    // 先应用开机自启注册（失败则不落盘，保证设置与系统状态一致）
    if autostart_changed {
        platform::set_autostart(settings.autostart)?;
    }
    let path = settings_path(&app)?;
    let json = serde_json::to_string_pretty(&settings).map_err(|e| e.to_string())?;
    std::fs::write(&path, json).map_err(|e| format!("保存设置失败: {e}"))?;

    {
        let mut r = state.inner().lock().map_err(|e| e.to_string())?;
        r.settings = settings.clone();
        if let Some(receiver) = &r.file_receiver {
            receiver.set_download_dir(&settings.receive_dir)?;
        }
    }
    if needs_relink {
        apply_link_config(state.inner(), &app).await?;
    }
    log::info!("设置已保存: {}", settings.peer_ip);
    Ok(())
}

// ======================== 网络状态 ========================

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct NetStatusView {
    /// 是否已配置对端 IP（网络层在跑）
    configured: bool,
    /// 跨屏共享是否开启（开关决定是否建仲裁器）
    cross_screen: bool,
    connected: bool,
    capture_ok: bool,
    mode: &'static str,
    linked: bool,
    sent: u64,
    received: u64,
    local_version: &'static str,
    peer_version: Option<String>,
    versions_match: bool,
}

#[tauri::command]
fn get_net_status(state: State<'_, Arc<Mutex<RouterState>>>) -> NetStatusView {
    let r = state.inner().lock().unwrap_or_else(|e| e.into_inner());
    let (connected, sent, received) = match &r.net {
        Some(n) => {
            let s = n.status();
            (s.connected, s.sent, s.received)
        }
        None => (false, 0, 0),
    };
    let (mode, linked) = match &r.arbiter {
        Some(a) => {
            let mode = if a.mode == Mode::Sink {
                "sink"
            } else {
                "source"
            };
            (mode, a.linked)
        }
        None => ("source", false),
    };
    NetStatusView {
        configured: r.net.is_some(),
        cross_screen: r.arbiter.is_some(),
        connected,
        capture_ok: r.capture_ok,
        mode,
        linked,
        sent,
        received,
        local_version: env!("CARGO_PKG_VERSION"),
        peer_version: r.peer_app_version.clone(),
        versions_match: connected
            && r.peer_app_version.as_deref() == Some(env!("CARGO_PKG_VERSION")),
    }
}

/// 发送指定路径的文件到对端（前端传完整路径）。
#[tauri::command]
fn send_file(state: State<'_, Arc<Mutex<RouterState>>>, path: String) -> Result<(), String> {
    let sender = {
        let r = state.inner().lock().map_err(|e| e.to_string())?;
        r.file_sender.clone()
    };
    let sender = sender.ok_or_else(|| "网络未连接，无法发送文件".to_string())?;
    sender
        .send_paths(vec![std::path::PathBuf::from(path)])
        .map(|_| ())
}

/// 弹出文件选择框，选完即发送（用 tauri-plugin-dialog）。
#[tauri::command]
async fn pick_and_send_file(
    app: AppHandle,
    state: State<'_, Arc<Mutex<RouterState>>>,
) -> Result<Option<String>, String> {
    use tauri_plugin_dialog::DialogExt;
    let picked = app
        .dialog()
        .file()
        .add_filter("所有文件", &["*"])
        .blocking_pick_files();
    let Some(picked) = picked else {
        return Ok(None);
    };
    let paths = picked
        .into_iter()
        .map(|path| path.into_path().map_err(|e| e.to_string()))
        .collect::<Result<Vec<_>, _>>()?;
    let sender = {
        let r = state.inner().lock().map_err(|e| e.to_string())?;
        r.file_sender.clone()
    };
    let sender = sender.ok_or_else(|| "网络未连接，无法发送文件".to_string())?;
    sender.send_paths(paths).map(Some)
}

#[tauri::command]
async fn pick_and_send_folder(
    app: AppHandle,
    state: State<'_, Arc<Mutex<RouterState>>>,
) -> Result<Option<String>, String> {
    use tauri_plugin_dialog::DialogExt;
    let Some(picked) = app.dialog().file().blocking_pick_folder() else {
        return Ok(None);
    };
    let path = picked.into_path().map_err(|e| e.to_string())?;
    let sender = state
        .inner()
        .lock()
        .map_err(|e| e.to_string())?
        .file_sender
        .clone()
        .ok_or_else(|| "网络未连接，无法发送文件夹".to_string())?;
    sender.send_paths(vec![path]).map(Some)
}

#[tauri::command]
fn pick_receive_directory(app: AppHandle) -> Result<Option<String>, String> {
    use tauri_plugin_dialog::DialogExt;
    app.dialog()
        .file()
        .blocking_pick_folder()
        .map(|path| {
            path.into_path()
                .map(|p| p.to_string_lossy().into_owned())
                .map_err(|e| e.to_string())
        })
        .transpose()
}

#[tauri::command]
fn cancel_file_transfer(
    state: State<'_, Arc<Mutex<RouterState>>>,
    id: String,
) -> Result<(), String> {
    let sender = state
        .inner()
        .lock()
        .map_err(|e| e.to_string())?
        .file_sender
        .clone()
        .ok_or_else(|| "网络未连接".to_string())?;
    sender.cancel(&id);
    Ok(())
}

#[tauri::command]
fn retry_file_transfer(
    state: State<'_, Arc<Mutex<RouterState>>>,
    id: String,
) -> Result<String, String> {
    let sender = state
        .inner()
        .lock()
        .map_err(|e| e.to_string())?
        .file_sender
        .clone()
        .ok_or_else(|| "网络未连接".to_string())?;
    sender.retry(&id)
}

#[cfg(test)]
mod mouse_binding_tests {
    use super::*;

    #[test]
    fn default_mouse_buttons_match_windows_ctrl_keyboard_translation() {
        let settings = Settings::default();
        for (button, key) in [(3, Key::Digit1), (4, Key::Digit2), (2, Key::Digit3)] {
            let actions =
                mouse_binding_actions(&settings, &Payload::MouseButton { button, down: true })
                    .expect("configured mouse button");
            assert_eq!(
                actions,
                vec![Action::Forward(Payload::Shortcut {
                    shortcut: NativeShortcut {
                        key,
                        modifiers: ModifierState {
                            super_key: true,
                            ..Default::default()
                        },
                    },
                })]
            );
        }
    }

    #[test]
    fn mouse_binding_release_is_consumed_without_second_shortcut() {
        let actions = mouse_binding_actions(
            &Settings::default(),
            &Payload::MouseButton {
                button: 3,
                down: false,
            },
        );
        assert_eq!(actions, Some(Vec::new()));
    }

    #[test]
    fn cleared_binding_consumes_button_without_action() {
        let mut settings = Settings::default();
        settings.mouse_back_shortcut = None;
        let actions = mouse_binding_actions(
            &settings,
            &Payload::MouseButton {
                button: 3,
                down: true,
            },
        );
        assert_eq!(actions, Some(Vec::new()));
    }
}

#[cfg(test)]
mod control_lease_tests {
    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(3);

    #[test]
    fn lease_ignores_rounds_without_established_control() {
        assert!(!lease_expired(None, Instant::now(), TIMEOUT));
    }

    #[test]
    fn lease_expires_only_after_timeout() {
        let now = Instant::now();
        assert!(!lease_expired(
            Some(now - Duration::from_secs(1)),
            now,
            TIMEOUT
        ));
        assert!(lease_expired(
            Some(now - Duration::from_secs(4)),
            now,
            TIMEOUT
        ));
    }

    #[test]
    fn udp_stall_requires_ready_link() {
        let now = Instant::now();
        let moving = Some(now - Duration::from_millis(100));
        assert!(!udp_pointer_stalled(false, moving, now, 5000));
    }

    #[test]
    fn udp_stall_ignores_idle_source() {
        let now = Instant::now();
        let idle = Some(now - Duration::from_secs(5));
        assert!(!udp_pointer_stalled(true, idle, now, 5000));
    }

    #[test]
    fn udp_stall_detected_while_moving() {
        let now = Instant::now();
        let moving = Some(now - Duration::from_millis(100));
        assert!(udp_pointer_stalled(true, moving, now, 2500));
        assert!(!udp_pointer_stalled(true, moving, now, 500));
    }
}

#[cfg(test)]
mod clipboard_pause_tests {
    use super::*;

    #[test]
    fn pause_blocks_sync_and_resume_keeps_disabled_setting_off() {
        // 暂停期间即使设置开启也不监听（收发双向都停）
        assert!(!clipboard_should_run(true, true));
        assert!(!clipboard_should_run(false, true));
        // 恢复后只看设置：原本关的仍保持关，原本开的重新监听
        assert!(!clipboard_should_run(false, false));
        assert!(clipboard_should_run(true, false));
    }
}
