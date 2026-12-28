// Windows 平台实现（M1）：低层钩子捕获 + SendInput 注入。
//
// 捕获：未跨屏的绝对位置、按键/点击/滚轮走 WH_MOUSE_LL / WH_KEYBOARD_LL；
//      Source 跨屏后的移动走 WM_INPUT 原始相对 delta。回调都在专用钩子线程。
// 注入：SendInput，VK + 扫描码 + 扩展位原样回放，保证左右 Ctrl/方向键等"同码键"不走样。
// 防回环：钩子结构体自带 INJECTED 标记（LLMHF_INJECTED / LLKHF_INJECTED），
//       注入的事件直接丢弃 —— M1 本机回环靠它防死循环，M2 对端注入防再转发。
//
// 链路：钩子回调 → 无界通道 → 消费线程 → on_event 回调（M1 里即注入器）。
// TODO(M2)：多显示器坐标（虚拟屏幕归一化）、X 键鼠标按键、键位映射接入 keys.rs。

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::{size_of, MaybeUninit};
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use windows::core::{implement, w, Error as WinError, HRESULT, HSTRING, PCWSTR};
use windows::Win32::Foundation::{
    BOOL, COLORREF, DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS,
    DV_E_FORMATETC, E_NOTIMPL, HGLOBAL, HINSTANCE, HWND, LPARAM, LRESULT, OLE_E_ADVISENOTSUPPORTED,
    POINT, POINTL, SIZE, S_OK, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
    GetObjectW, GetSysColor, ReleaseDC, SelectObject, BITMAP, BITMAPINFO, BITMAPINFOHEADER,
    DIB_RGB_COLORS, HBRUSH, HBITMAP, HGDIOBJ, SYS_COLOR_INDEX,
};
use windows::Win32::System::Com::{
    CoCreateInstance, IAdviseSink, IDataObject, IDataObject_Impl, IEnumFORMATETC, IEnumSTATDATA,
    CLSCTX_INPROC_SERVER, DVASPECT_CONTENT, FORMATETC, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
    GetClipboardSequenceNumber, OpenClipboard, RegisterClipboardFormatW,
    RemoveClipboardFormatListener, SetClipboardData,
};
use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::{
    DoDragDrop, IDropSource, IDropSource_Impl, IDropTarget, OleInitialize, OleUninitialize,
    RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop, CF_DIB, CF_HDROP, CF_UNICODETEXT,
    DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE,
};
use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::System::Threading::{GetCurrentProcess, GetCurrentThreadId};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SendInput, SetCapture, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
    KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, MOUSEEVENTF_ABSOLUTE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_WHEEL, MOUSEINPUT, VIRTUAL_KEY,
};
use windows::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT,
    RAWINPUTDEVICE, RAWINPUTHEADER, RIDEV_INPUTSINK, RID_INPUT, RIM_TYPEMOUSE,
};
use windows::Win32::UI::Shell::{
    CLSID_DragDropHelper, DragQueryFileW, IDragSourceHelper, SHGetFileInfoW, SHDRAGIMAGE,
    SHFILEINFOW, SHGFI_FLAGS, SHGFI_ICON, SHGFI_LARGEICON, SHGFI_USEFILEATTRIBUTES,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CopyIcon, CreateCursor, CreateWindowExW, DefWindowProcW, DestroyCursor,
    DestroyIcon, DestroyWindow, DispatchMessageW, DrawIconEx, GetCursorPos, GetIconInfo, GetMessageW,
    GetSystemMetrics, LoadCursorFromFileW, LoadCursorW, PostThreadMessageW, RegisterClassW,
    SetCursorPos, SetLayeredWindowAttributes, SetSystemCursor, SetWindowsHookExW, ShowWindow,
    SystemParametersInfoW, TranslateMessage, UnhookWindowsHookEx, UnregisterClassW, DI_NORMAL,
    HCURSOR, HICON, ICONINFO, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_INJECTED, LLMHF_INJECTED,
    LWA_ALPHA, MSG, MSLLHOOKSTRUCT, SM_CXSCREEN, SM_CYSCREEN, SPI_SETCURSORS, SW_HIDE, SW_SHOWNA,
    SYSTEM_CURSOR_ID, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, WH_KEYBOARD_LL, WH_MOUSE_LL,
    WM_CLIPBOARDUPDATE, WM_INPUT, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_QUIT, WM_RBUTTONDOWN,
    WM_RBUTTONUP, WM_SETCURSOR, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDOWN, WM_XBUTTONUP,
    WNDCLASSW, WNDCLASS_STYLES, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_POPUP,
};

use crate::core::keys::{
    map_modifiers, translate_macos_shortcut_to_windows, Key, ModifierState, ShortcutStroke,
};
use crate::core::protocol::Payload;

/// 平台标记：来源端是否 Mac（用于键位映射方向）。
pub const TARGET_IS_MAC: bool = false;

// 钩子回调往消费线程送事件的通道（线程局部：钩子线程装填）
thread_local! {
    static HOOK_SENDER: RefCell<Option<Sender<Payload>>> = const { RefCell::new(None) };
}

/// 是否过滤注入事件。RUISS_NO_SUPPRESS=1 时不过滤——仅供自动化验证捕获链路
/// （用 SendInput 造"伪真实"事件喂给钩子），正常使用永远过滤。
fn suppress_injected() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("RUISS_NO_SUPPRESS").as_deref() != Ok("1"))
}

/// 跨屏期间是否拦截本机键盘/点击/滚轮（只转发对端，本机不生效；移动放行）。
static BLOCK_LOCAL_INPUT: AtomicBool = AtomicBool::new(false);
/// 每轮 Windows Source 跨屏只记录一次首个 Raw Input delta，便于区分握手与采集故障。
static RAW_MOVE_SEEN: AtomicBool = AtomicBool::new(false);

/// 本机是否处于"被控端"（Sink）：此时吞掉本机 MouseMove——光标只跟对端注入走，
/// 否则本机鼠标一动光标就被抢走，与对端注入"打架" → 双鼠标/乱跳。
static SINK_ACTIVE: AtomicBool = AtomicBool::new(false);

/// 全屏透明"罩子"窗口句柄（存 isize：HWND 是裸指针不 Send，不能进 static Mutex）。
/// 跨屏期间盖住整个桌面，鼠标移动消息打在罩子上（桌面收不到）→ 桌面文件零 hover；
/// 低层钩子仍在罩子之前拿到事件，转发数据链完全不受影响。
static SHIELD_HWND: Mutex<Option<isize>> = Mutex::new(None);
static PENDING_DRAG_PATHS: Mutex<Option<(Instant, Vec<String>)>> = Mutex::new(None);
static DRAG_PROBE_STARTED: AtomicBool = AtomicBool::new(false);
/// Set after the edge probe hands captured paths to the cross-screen coordinator. The
/// following synthetic left-up completes Explorer's OLE loop as a successful COPY into
/// the hand-off target instead of cancelling it with Esc (which flashes a prohibited icon).
static EDGE_DROP_HANDOFF: AtomicBool = AtomicBool::new(false);

/// 紧急解锁热键是否被按下（Ctrl+Alt+Shift+R）。
/// 跨屏期间本机点击/键盘都被钩子吞掉、光标又被 SetSystemCursor 换成透明图标，
/// 用户看不见鼠标也点不动任何窗口（托盘也点不到）。这个热键由低层键盘钩子在
/// "吞事件之前"识别，是唯一不依赖鼠标的自救入口。lib.rs 的 tick 循环轮询它。
static FORCE_RELEASE_REQUESTED: AtomicBool = AtomicBool::new(false);

/// 供上层（lib.rs tick 循环）取用并清除紧急解锁请求。
pub fn take_force_release_request() -> bool {
    FORCE_RELEASE_REQUESTED.swap(false, Ordering::SeqCst)
}

/// 判定这次按键是否是紧急解锁组合（Ctrl+Alt+Shift+R，R=0x52）。
/// 用 GetAsyncKeyState 直接查物理修饰键状态，不依赖钩子维护的按键表。
fn is_emergency_release_hotkey(wparam: u32, vk: u32) -> bool {
    if vk != 0x52 {
        return false;
    }
    if !matches!(wparam, WM_KEYDOWN | WM_SYSKEYDOWN) {
        return false;
    }
    const VK_CONTROL: i32 = 0x11;
    const VK_MENU: i32 = 0x12; // Alt
    const VK_SHIFT: i32 = 0x10;
    unsafe {
        let down = |vk: i32| (GetAsyncKeyState(vk) as u16 & 0x8000) != 0;
        down(VK_CONTROL) && down(VK_MENU) && down(VK_SHIFT)
    }
}

pub fn set_local_input_blocked(blocked: bool) {
    BLOCK_LOCAL_INPUT.store(blocked, Ordering::Relaxed);
    if blocked {
        RAW_MOVE_SEEN.store(false, Ordering::Relaxed);
    }
    // 罩子窗口开合与跨屏状态联动：显示罩子（不抢焦点）或收起
    if let Ok(g) = SHIELD_HWND.lock() {
        if let Some(raw) = *g {
            let hwnd = HWND(raw as *mut c_void);
            unsafe {
                let _ = ShowWindow(hwnd, if blocked { SW_SHOWNA } else { SW_HIDE });
            }
        }
    }
}

/// 设置本机是否为被控端（Sink）。被控期间吞掉本机 MouseMove（防双鼠标）。
pub fn set_sink_active(active: bool) {
    SINK_ACTIVE.store(active, Ordering::Relaxed);
}

/// 从 WM_INPUT 读取物理鼠标的原始相对位移。只在本机作为 Source 跨屏时发送；
/// Sink 期间及正常本机使用时完全忽略，避免与低层钩子或远端注入重复。
unsafe fn forward_raw_mouse(lparam: LPARAM) {
    if !BLOCK_LOCAL_INPUT.load(Ordering::Relaxed) || SINK_ACTIVE.load(Ordering::Relaxed) {
        return;
    }

    let header_size = size_of::<RAWINPUTHEADER>() as u32;
    let mut required = 0u32;
    let handle = HRAWINPUT(lparam.0 as *mut c_void);
    if GetRawInputData(handle, RID_INPUT, None, &mut required, header_size) == u32::MAX
        || required > size_of::<RAWINPUT>() as u32
    {
        return;
    }

    let mut raw = MaybeUninit::<RAWINPUT>::zeroed();
    let mut size = size_of::<RAWINPUT>() as u32;
    let read = GetRawInputData(
        handle,
        RID_INPUT,
        Some(raw.as_mut_ptr().cast()),
        &mut size,
        header_size,
    );
    if read == u32::MAX || read < header_size {
        return;
    }

    let raw = raw.assume_init();
    if raw.header.dwType != RIM_TYPEMOUSE.0 {
        return;
    }
    let mouse = raw.data.mouse;
    let Some((dx, dy)) = raw_relative_delta(mouse.usFlags.0, mouse.lLastX, mouse.lLastY) else {
        return;
    };
    if !RAW_MOVE_SEEN.swap(true, Ordering::Relaxed) {
        log::info!("Windows Source 已收到首个 Raw Input delta ({dx}, {dy})");
    }

    HOOK_SENDER.with(|s| {
        if let Some(tx) = s.borrow().as_ref() {
            let _ = tx.send(Payload::MouseMoveRelative { dx, dy });
        }
    });
}

fn raw_relative_delta(flags: u16, dx: i32, dy: i32) -> Option<(i32, i32)> {
    // 绝大多数鼠标和精确式触控板通过 Raw Input 提供相对位移。绝对式数字化设备的
    // lLastX/lLastY 是 0..65535 坐标，不能当成 delta，否则会让远端光标瞬移。
    if flags & MOUSE_MOVE_ABSOLUTE.0 != 0 || (dx == 0 && dy == 0) {
        None
    } else {
        Some((dx, dy))
    }
}

fn register_raw_mouse(hwnd: HWND) -> Result<()> {
    let device = RAWINPUTDEVICE {
        usUsagePage: 0x01, // Generic Desktop Controls
        usUsage: 0x02,     // Mouse
        dwFlags: RIDEV_INPUTSINK,
        hwndTarget: hwnd,
    };
    unsafe { RegisterRawInputDevices(&[device], size_of::<RAWINPUTDEVICE>() as u32) }
        .map_err(|e| anyhow!("Raw Input 鼠标注册失败: {e}"))
}

/// 罩子窗口的窗口过程：接收 Raw Input，并在跨屏期间接住桌面鼠标消息。
/// WM_SETCURSOR 返回 TRUE：拦截系统自动设置光标——否则鼠标移到罩子上时
/// Windows 可能显示忙碌转圈/箭头（SetSystemCursor 替换不覆盖的场景）。
unsafe extern "system" fn shield_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_INPUT {
        forward_raw_mouse(lparam);
        // WM_INPUT 仍交给 DefWindowProcW 完成系统清理。
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    if msg == WM_SETCURSOR {
        return LRESULT(1); // TRUE：光标已处理，系统不要切换
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// 创建全屏透明罩子窗口（WS_EX_LAYERED 全透明 + 置顶 + 不激活）。
/// 创建后默认隐藏，跨屏开始由 set_local_input_blocked(true) 显示。
fn create_shield_window() -> Option<HWND> {
    unsafe {
        let class = w!("RuissShieldWindow");
        let hinst: HINSTANCE = GetModuleHandleW(None).ok()?.into();
        let wc = WNDCLASSW {
            style: WNDCLASS_STYLES(0),
            lpfnWndProc: Some(shield_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: HICON::default(),
            hCursor: HCURSOR::default(),
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: class,
        };
        // 类可能已被本进程注册（重复 start），忽略 ERR_ALREADY_EXISTS 即可
        let _ = RegisterClassW(&wc);
        let (w, h) = screen_size();
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
            class,
            w!("RuissShield"),
            WS_POPUP,
            0,
            0,
            w,
            h,
            None,
            None,
            hinst,
            None,
        )
        .ok()?;
        // alpha=1：肉眼不可见但 hit-test 有效（alpha=0 可能被系统当点击穿透）
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 1, LWA_ALPHA);
        Some(hwnd)
    }
}

/// 捕获器：两个低层钩子 + 钩子线程 + 消费线程。
pub struct InputCapturer {
    /// 钩子线程 ID（stop 时 PostThreadMessage 让它退出消息循环）
    thread_id: u32,
    hook_thread: JoinHandle<()>,
    consume_thread: JoinHandle<()>,
}

impl InputCapturer {
    /// 启动捕获。`on_event` 在独立消费线程里被调用，不阻塞钩子回调。
    pub fn start(on_event: impl Fn(Payload) + Send + 'static) -> Result<Self> {
        let (tx, rx): (Sender<Payload>, Receiver<Payload>) = mpsc::channel();
        // 钩子线程安装完成后回传线程 ID（成功）或错误（失败）
        let (ready_tx, ready_rx) = mpsc::channel::<Result<u32>>();

        let consume_thread = thread::Builder::new()
            .name("ruiss-input-consumer".into())
            .spawn(move || {
                while let Ok(p) = rx.recv() {
                    on_event(p);
                }
            })?;

        let hook_thread = thread::Builder::new()
            .name("ruiss-hook".into())
            .spawn(move || run_hook_loop(tx, ready_tx))?;

        match ready_rx.recv() {
            Ok(Ok(tid)) => Ok(Self {
                thread_id: tid,
                hook_thread,
                consume_thread,
            }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(anyhow!("钩子线程异常退出")),
        }
    }

    /// 停止捕获：通知消息循环退出，钩子卸载，两个线程 join。
    pub fn stop(self) {
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        let _ = self.hook_thread.join();
        let _ = self.consume_thread.join();
    }
}

/// 钩子线程主体：装填通道 → 装钩子 → 泵消息循环。
/// 低层钩子回调必须由本线程的消息循环驱动。
fn run_hook_loop(tx: Sender<Payload>, ready: Sender<Result<u32>>) {
    let tid = unsafe { GetCurrentThreadId() };
    HOOK_SENDER.with(|s| *s.borrow_mut() = Some(tx.clone()));

    let mouse_hook = match unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), None, 0) } {
        Ok(h) => h,
        Err(e) => return finish_hook_setup_failed(ready, format!("WH_MOUSE_LL 安装失败: {e}")),
    };
    let keyboard_hook =
        match unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), None, 0) } {
            Ok(h) => h,
            Err(e) => {
                unsafe {
                    let _ = UnhookWindowsHookEx(mouse_hook);
                }
                return finish_hook_setup_failed(ready, format!("WH_KEYBOARD_LL 安装失败: {e}"));
            }
        };

    log::info!("低层钩子已安装（鼠标 + 键盘）");
    // 创建全屏透明罩子窗口（默认隐藏）：跨屏期间盖住桌面 → 桌面文件零 hover。
    // 窗口在钩子线程创建，消息循环泵它的消息；ShowWindow 由 set_local_input_blocked 从外部控制。
    match create_shield_window() {
        Some(hwnd) => {
            if let Err(e) = register_raw_mouse(hwnd) {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                    let _ = UnhookWindowsHookEx(keyboard_hook);
                    let _ = UnhookWindowsHookEx(mouse_hook);
                }
                return finish_hook_setup_failed(ready, e.to_string());
            }
            if let Ok(mut g) = SHIELD_HWND.lock() {
                *g = Some(hwnd.0 as isize);
            }
            log::info!("罩子窗口和 Raw Input 相对鼠标已就绪");
        }
        None => {
            unsafe {
                let _ = UnhookWindowsHookEx(keyboard_hook);
                let _ = UnhookWindowsHookEx(mouse_hook);
            }
            return finish_hook_setup_failed(ready, "Raw Input 目标窗口创建失败".into());
        }
    }
    let _ = ready.send(Ok(tid));

    // 消息循环：GetMessageW 收到 WM_QUIT 返回 FALSE，循环结束
    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // 清理：销毁罩子窗口 + 卸钩子 + 释放通道（Sender 全部 drop 后消费线程自然退出）
    if let Ok(mut g) = SHIELD_HWND.lock() {
        if let Some(raw) = g.take() {
            let hwnd = HWND(raw as *mut c_void);
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
    }
    unsafe {
        let _ = UnhookWindowsHookEx(keyboard_hook);
        let _ = UnhookWindowsHookEx(mouse_hook);
    }
    HOOK_SENDER.with(|s| *s.borrow_mut() = None);
    log::info!("钩子线程已退出");
}

/// 钩子安装失败：清通道引用、回传错误。
fn finish_hook_setup_failed(ready: Sender<Result<u32>>, msg: String) {
    log::error!("{msg}");
    HOOK_SENDER.with(|s| *s.borrow_mut() = None);
    let _ = ready.send(Err(anyhow!(msg)));
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // 低层钩子回调是 extern "system"：在里面 panic 会直接 abort 整个进程
    // （Rust 不允许 unwind 穿过 FFI 边界）。整个判定包进 catch_unwind，
    // 任何异常只降级成"这一个事件原样放行"，不让一次 panic 打断输入链路。
    let swallow = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if code < 0 {
            return false;
        }
        let ms = &*(lparam.0 as *const MSLLHOOKSTRUCT);
        let msg = wparam.0 as u32;
        // 注入事件（含本机回环的回声）一般直接丢弃，防死循环。
        // 但滚轮豁免：罗技 Options/G Hub 等第三方软件用 SendInput 注入平滑滚动事件，
        // 这些事件也带 LLMHF_INJECTED 标记，过滤会导致滚动完全失效。
        // 豁免是安全的——跨屏时注入发生在对端机器上，不产生本地回环；
        // Sink 侧 Arbiter 不会转发任何事件，也不会形成死循环。
        let is_wheel = msg == WM_MOUSEWHEEL || msg == 0x020E;
        let is_xbutton = msg == WM_XBUTTONDOWN || msg == WM_XBUTTONUP;
        let injected = ms.flags & LLMHF_INJECTED != 0;
        let source_injected_xbutton = is_xbutton
            && BLOCK_LOCAL_INPUT.load(Ordering::Relaxed)
            && !SINK_ACTIVE.load(Ordering::Relaxed);
        // 注入滚轮放行标记：对端注入的滚轮（LLMHF_INJECTED + 滚轮消息）不得吞——
        // Sink 侧吞掉注入滚轮会导致对端滚动在本机失效（mac→win 滚动失效根因）。
        // 罗技平滑滚动同样带 INJECTED，一并放行；Sink 时本机无人操作，无双滚副作用。
        let injected_wheel = is_wheel && injected;
        if !suppress_injected() || !injected || is_wheel || source_injected_xbutton {
            if let Some(p) = mouse_to_payload(wparam.0 as u32, ms) {
                log::debug!("捕获: {p:?}");
                // 跨屏期间：点击/滚轮吞掉（只转发对端，本机不生效）；移动放行（本机光标还要动）。
                // 被控端（Sink）：本机 MouseMove 不吞——光标跟随本机鼠标，用户可推到
                // 出口边反向夺回控制权（自由双向切换，见 arbiter.on_cursor 的 Sink 分支）。
                // 例外：注入滚轮（injected_wheel）不吞——那是对端转发来的滚动，放行让本机页面滚动。
                let swallow = (BLOCK_LOCAL_INPUT.load(Ordering::Relaxed)
                    || SINK_ACTIVE.load(Ordering::Relaxed))
                    && matches!(p, Payload::MouseButton { .. } | Payload::MouseWheel { .. })
                    && !injected_wheel;
                // Source 跨屏后的移动改由 WM_INPUT 发送相对 delta。这里继续处理
                // 点击/滚轮；绝对 MouseMove 只在未跨屏或 Sink 本机夺回时进入仲裁器。
                let source_raw_move = msg == WM_MOUSEMOVE
                    && BLOCK_LOCAL_INPUT.load(Ordering::Relaxed)
                    && !SINK_ACTIVE.load(Ordering::Relaxed);
                if !source_raw_move {
                    HOOK_SENDER.with(|s| {
                        if let Some(tx) = s.borrow().as_ref() {
                            let _ = tx.send(p);
                        }
                    });
                }
                if swallow {
                    return true;
                }
                // 移动补藏：跨屏期间每个真实鼠标移动事件后补一次隐藏
                // （对抗 tao 等外部 ShowCursor(TRUE) 把计数拉回 0）
                if wparam.0 as u32 == WM_MOUSEMOVE {
                    enforce_cursor_hidden();
                }
            }
        }
        false
    }))
    .unwrap_or(false);
    if swallow {
        return LRESULT(1);
    }
    CallNextHookEx(None, code, wparam, lparam)
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // 同 mouse_proc：extern "system" 回调里 panic 会 abort 整个进程，
    // 这里把判定包进 catch_unwind，异常只降级为"放行这一个按键"。
    let swallow = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if code < 0 {
            return false;
        }
        let ks = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        // 紧急解锁热键必须在"吞事件"之前识别：跨屏期间本机键盘整体被吞，
        // 这里漏掉就等于用户没有任何自救入口（光标也是隐藏的，托盘点不到）。
        if is_emergency_release_hotkey(wparam.0 as u32, ks.vkCode) {
            FORCE_RELEASE_REQUESTED.store(true, Ordering::SeqCst);
            log::warn!("[EMERGENCY] 检测到紧急解锁热键 Ctrl+Alt+Shift+R");
        }
        let injected = ks.flags.0 & LLKHF_INJECTED.0 != 0;
        let blocked = BLOCK_LOCAL_INPUT.load(Ordering::Relaxed);
        let sink = SINK_ACTIVE.load(Ordering::Relaxed);
        // Windows 作为 Source 控制对端时，Logi Options/G Hub 生成的快捷键也是用户
        // 当前鼠标操作的一部分。接管并吞掉这些 injected 键，才能把侧滚轮映射的
        // Win+Ctrl+Left/Right 转发给 Mac，同时阻止 Windows 本机切换桌面。
        // Sink 侧仍严格过滤 injected 键，避免对端 SendInput 被再次转发形成回环。
        if should_capture_keyboard_event(suppress_injected(), injected, blocked, sink) {
            if let Some(p) = keyboard_to_payload(wparam.0 as u32, ks) {
                log::debug!("捕获: {p:?}");
                if injected
                    && matches!(
                        &p,
                        Payload::Key {
                            key: Key::ArrowLeft | Key::ArrowRight,
                            down: true,
                            ..
                        }
                    )
                {
                    log::info!(
                        "[WIN-KEY] 已接管软件生成的桌面切换方向键 vk=0x{:02X}",
                        ks.vkCode
                    );
                }
                // 跨屏期间：键盘事件吞掉（只转发对端，本机不生效）
                let swallow = blocked || sink;
                HOOK_SENDER.with(|s| {
                    if let Some(tx) = s.borrow().as_ref() {
                        let _ = tx.send(p);
                    }
                });
                if swallow {
                    return true;
                }
            }
        }
        false
    }))
    .unwrap_or(false);
    if swallow {
        return LRESULT(1);
    }
    CallNextHookEx(None, code, wparam, lparam)
}

fn should_capture_keyboard_event(
    suppress_injected_events: bool,
    injected: bool,
    blocked: bool,
    sink: bool,
) -> bool {
    !suppress_injected_events || !injected || (blocked && !sink)
}

fn mouse_to_payload(wparam: u32, ms: &MSLLHOOKSTRUCT) -> Option<Payload> {
    match wparam {
        WM_MOUSEMOVE => {
            let (w, h) = screen_size();
            Some(Payload::MouseMove {
                x: ms.pt.x,
                y: ms.pt.y,
                src_w: w as u32,
                src_h: h as u32,
            })
        }
        WM_LBUTTONDOWN => Some(Payload::MouseButton {
            button: 0,
            down: true,
        }),
        WM_LBUTTONUP => Some(Payload::MouseButton {
            button: 0,
            down: false,
        }),
        WM_RBUTTONDOWN => Some(Payload::MouseButton {
            button: 1,
            down: true,
        }),
        WM_RBUTTONUP => Some(Payload::MouseButton {
            button: 1,
            down: false,
        }),
        WM_MBUTTONDOWN => Some(Payload::MouseButton {
            button: 2,
            down: true,
        }),
        WM_MBUTTONUP => Some(Payload::MouseButton {
            button: 2,
            down: false,
        }),
        WM_XBUTTONDOWN => Some(Payload::MouseButton {
            button: xbutton_id(ms)?,
            down: true,
        }),
        WM_XBUTTONUP => Some(Payload::MouseButton {
            button: xbutton_id(ms)?,
            down: false,
        }),
        WM_MOUSEWHEEL => {
            let dy = wheel_delta(ms, &WHEEL_ACCUM_V);
            if dy == 0 {
                return None;
            }
            Some(Payload::MouseWheel { dx: 0, dy })
        }
        0x020E => {
            // WM_MOUSEHWHEEL（0.58 未导出该常量）
            let dx = wheel_delta(ms, &WHEEL_ACCUM_H);
            if dx == 0 {
                return None;
            }
            Some(Payload::MouseWheel { dx, dy: 0 })
        }
        _ => None,
    }
}

/// XBUTTON1/2 live in the high word of MSLLHOOKSTRUCT.mouseData.
/// Ruiss reserves button 3 for Back and button 4 for Forward.
fn xbutton_id(ms: &MSLLHOOKSTRUCT) -> Option<u8> {
    xbutton_id_from_mouse_data(ms.mouseData)
}

fn xbutton_id_from_mouse_data(mouse_data: u32) -> Option<u8> {
    match (mouse_data >> 16) & 0xffff {
        1 => Some(3),
        2 => Some(4),
        _ => None,
    }
}

/// 注入侧最后已知光标位置（Sink 侧返回判定用）。
static LAST_INJECTED: Mutex<Option<(i32, i32)>> = Mutex::new(None);

/// 最近一次注入到本机的光标位置（None = 还没注入过移动）。
pub fn last_injected_pos() -> Option<(i32, i32)> {
    *LAST_INJECTED.lock().unwrap_or_else(|e| e.into_inner())
}

/// 跨屏期间是否抑制本机光标显示（Source linked 或 Sink 都为 true）。
/// 使用 SetSystemCursor 替换系统光标资源为透明图标——内核级替换，
/// 不受 per-thread ShowCursor 计数器或其他窗口 SetCursor 影响。
static CURSOR_SUPPRESS: AtomicBool = AtomicBool::new(false);
/// 启动时无条件恢复一次系统光标；后续只有确实隐藏过才执行昂贵的 SPI_SETCURSORS。
static CURSOR_STARTUP_RESTORED: AtomicBool = AtomicBool::new(false);

/// 创建 1x1 全透明光标。
/// AND 掩码全 1（不改变桌面像素），XOR 掩码全 0（不绘制任何像素）→ 完全透明。
fn create_transparent_cursor() -> Option<HCURSOR> {
    unsafe {
        let and_mask: [u8; 4] = [0xFF, 0xFF, 0xFF, 0xFF];
        let xor_mask: [u8; 4] = [0x00, 0x00, 0x00, 0x00];
        CreateCursor(
            None,
            0,
            0,
            1,
            1,
            and_mask.as_ptr() as *const c_void,
            xor_mask.as_ptr() as *const c_void,
        )
        .ok()
    }
}

/// 隐藏本机光标 — 用 SetSystemCursor 把系统光标资源替换为透明图标。
/// 不管哪个窗口通过 LoadCursor/SetCursor 显示光标，拿到的都是透明图。
pub fn hide_cursor() {
    if CURSOR_SUPPRESS.swap(true, Ordering::Relaxed) {
        return; // 已在隐藏状态
    }

    // 需要替换的系统光标类型（覆盖最常用的；32514 = OCR_WAIT 纯转圈也要盖，
    // 否则跨屏时 Windows 切到忙碌光标会显示转圈）
    let cursor_ids: [SYSTEM_CURSOR_ID; 5] = [
        SYSTEM_CURSOR_ID(32512), // OCR_NORMAL      — 箭头
        SYSTEM_CURSOR_ID(32513), // OCR_IBEAM       — 文本选择
        SYSTEM_CURSOR_ID(32514), // OCR_WAIT        — 忙碌（纯转圈）
        SYSTEM_CURSOR_ID(32649), // OCR_HAND        — 手型（链接悬停）
        SYSTEM_CURSOR_ID(32650), // OCR_APPSTARTING — 后台忙（转圈+箭头）
    ];

    for &id in &cursor_ids {
        // SetSystemCursor 会销毁传入的光标句柄，所以每次新建一个
        if let Some(c) = create_transparent_cursor() {
            let _ = unsafe { SetSystemCursor(c, id) };
        }
    }

    log::info!("已隐藏光标（SetSystemCursor 替换为透明图标）");
}

/// 恢复显示本机光标 — SPI_SETCURSORS 从注册表重新加载所有系统光标，
/// 再做逐项像素兜底（注册表里为空的 IBeam/Crosshair 光 SPI 刷不回来）。
/// 无条件执行（不检查 CURSOR_SUPPRESS）：即使上次运行崩溃/被强杀导致
/// 系统光标停留在透明状态，本次启动调用也能恢复。
pub fn show_cursor() {
    let was_suppressed = CURSOR_SUPPRESS.swap(false, Ordering::Relaxed);
    let first_restore = !CURSOR_STARTUP_RESTORED.swap(true, Ordering::Relaxed);
    if !was_suppressed && !first_restore {
        return;
    }

    // SPI_SETCURSORS：通知系统从 HKCU\Control Panel\Cursors 重新加载所有光标
    unsafe {
        let _ = SystemParametersInfoW(
            SPI_SETCURSORS,
            0,
            None,
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
    }

    // 逐项兜底：SPI_SETCURSORS 对注册表里是空字符串的光标项（默认方案里的
    // IBeam / Crosshair）刷不回来，实测文本光标可见像素仍为 0 → 显式恢复。
    let repaired = repair_invisible_cursors();
    if repaired.is_empty() {
        log::info!("已恢复光标（SPI_SETCURSORS 从注册表重载）");
    } else {
        log::info!("已恢复光标（SPI_SETCURSORS + 像素兜底显式恢复 {repaired:?}）");
    }
}

/// 逐项像素兜底的恢复表：系统光标 id → `%WINDIR%\cursors` 下的系统自带光标文件。
/// 覆盖 hide_cursor 替换的 5 个 id（32512/32513/32514/32649/32650），外加
/// OCR_CROSS(32515)：默认 Windows 方案里注册表 Crosshair 也是空串，同样刷不回来。
const CURSOR_REPAIR_TABLE: [(u32, &str); 6] = [
    (32512, "aero_arrow.cur"),   // OCR_NORMAL      — 箭头
    (32513, "beam_r.cur"),       // OCR_IBEAM       — 文本选择
    (32514, "aero_busy.ani"),    // OCR_WAIT        — 忙碌（纯转圈）
    (32649, "aero_link.cur"),    // OCR_HAND        — 手型（链接悬停）
    (32650, "aero_working.ani"), // OCR_APPSTARTING — 后台忙（转圈+箭头）
    (32515, "cross_r.cur"),      // OCR_CROSS       — 十字
];

/// 把 HBITMAP 按 32 位 BGRA 自上而下读进 `buf`，返回读到的行数（0 = 失败）。
unsafe fn read_bitmap_bgra(hbm: HBITMAP, w: i32, h: i32, buf: &mut [u8]) -> i32 {
    let mut bi = BITMAPINFO::default();
    bi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    bi.bmiHeader.biWidth = w;
    bi.bmiHeader.biHeight = -h; // 负高度 = 自上而下
    bi.bmiHeader.biPlanes = 1;
    bi.bmiHeader.biBitCount = 32;
    bi.bmiHeader.biCompression = 0; // BI_RGB
    let dc = GetDC(None);
    let lines = GetDIBits(
        dc,
        hbm,
        0,
        h as u32,
        Some(buf.as_mut_ptr() as *mut c_void),
        &mut bi,
        DIB_RGB_COLORS,
    );
    ReleaseDC(None, dc);
    lines
}

/// 清理 GetIconInfo 交出来的两份位图（调用方负责，GetIconInfo 不会回收）。
unsafe fn free_icon_bitmaps(info: &ICONINFO) {
    if !info.hbmColor.is_invalid() {
        let _ = DeleteObject(info.hbmColor);
    }
    if !info.hbmMask.is_invalid() {
        let _ = DeleteObject(info.hbmMask);
    }
}

/// 读系统光标当前位图的可见像素数：0/1 = 事实上看不见（被透明图替换过），
/// -1 = 读不到（按「不处理」对待，避免误伤用户自定义的光标方案）。
fn cursor_visible_pixels(id: u32) -> i32 {
    unsafe {
        // 标准系统光标把 id 当资源名传（MAKEINTRESOURCE）。
        let Ok(hicon) = LoadCursorW(HINSTANCE::default(), PCWSTR(id as usize as *const u16)) else {
            return -1;
        };
        let mut info = ICONINFO::default();
        // HCURSOR 与 HICON 是同一句柄类型，GetIconInfo 的签名要 HICON。
        if GetIconInfo(HICON(hicon.0), &mut info).is_err() {
            return -1;
        }

        // 彩色光标（32 位 ARGB）：alpha != 0 的像素才算看得见。
        if !info.hbmColor.is_invalid() {
            let mut bmp = BITMAP::default();
            let got = GetObjectW(
                info.hbmColor,
                size_of::<BITMAP>() as i32,
                Some(&mut bmp as *mut _ as *mut c_void),
            );
            let (w, h) = (bmp.bmWidth, bmp.bmHeight);
            if got == 0 || w <= 0 || h <= 0 || w > 256 || h > 256 {
                free_icon_bitmaps(&info);
                return -1;
            }
            let mut buf = vec![0u8; w as usize * h as usize * 4];
            let lines = read_bitmap_bgra(info.hbmColor, w, h, &mut buf);
            free_icon_bitmaps(&info);
            if lines == 0 {
                return -1;
            }
            return buf.chunks_exact(4).filter(|px| px[3] != 0).count() as i32;
        }

        // 单色光标（CreateCursor 造出来的透明光标就是这种，hbmColor 为空）：
        // hbmMask 高 = 2×光标高，上半是 AND 掩码、下半是 XOR 掩码。
        if info.hbmMask.is_invalid() {
            return -1;
        }
        let mut mask = BITMAP::default();
        let got = GetObjectW(
            info.hbmMask,
            size_of::<BITMAP>() as i32,
            Some(&mut mask as *mut _ as *mut c_void),
        );
        let (w, h) = (mask.bmWidth, mask.bmHeight);
        if got == 0 || w <= 0 || h <= 0 || w > 256 || h > 512 {
            free_icon_bitmaps(&info);
            return -1;
        }
        let mut buf = vec![0u8; w as usize * h as usize * 4];
        let lines = read_bitmap_bgra(info.hbmMask, w, h, &mut buf);
        free_icon_bitmaps(&info);
        if lines == 0 {
            return -1;
        }
        // 行主序 BGRA 是同一套内存布局，逐像素按下标读（与下标布局无关）。
        let half = h / 2;
        let px = |x: i32, y: i32, ch: usize| -> u8 {
            buf[((y * w + x) as usize) * 4 + ch]
        };
        let mut visible = 0;
        for y in half..h {
            for x in 0..w {
                if px(x, y, 0) != 0 || px(x, y, 1) != 0 || px(x, y, 2) != 0 {
                    visible += 1; // XOR != 0 → 画出来的像素
                }
            }
        }
        for y in 0..half {
            for x in 0..w {
                if px(x, y, 0) == 0 {
                    visible += 1; // AND == 0 → 不透明的像素
                }
            }
        }
        visible
    }
}

/// 用系统自带光标文件显式 SetSystemCursor 换回一个仍不可见的光标。
fn restore_cursor_from_system_file(id: u32, file: &str) -> bool {
    let win_dir = std::env::var_os("WINDIR")
        .or_else(|| std::env::var_os("SystemRoot"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let path = win_dir.join("cursors").join(file);
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let Ok(src) = LoadCursorFromFileW(PCWSTR(wide.as_ptr())) else {
            return false;
        };
        // SetSystemCursor 会销毁传入的句柄，必须给一份副本（CopyIcon 返回 HICON，转回 HCURSOR）。
        let copy = CopyIcon(HICON(src.0));
        // LoadCursorFromFileW 建的光标句柄由调用方负责销毁（此前漏了，每次兜底泄漏 1 个）。
        let _ = DestroyCursor(src);
        let Ok(copy) = copy else {
            return false;
        };
        SetSystemCursor(HCURSOR(copy.0), SYSTEM_CURSOR_ID(id)).is_ok()
    }
}

/// 逐项像素兜底：遍历被替换过的系统光标，可见像素 ≤ 1（事实上的透明残留）
/// 就用 `%WINDIR%\cursors` 里的系统光标文件显式换回。返回被修好的光标 id。
/// 调用点：show_cursor（跨屏归还后）以及启动时的首次 show_cursor（强杀后残留）。
pub fn repair_invisible_cursors() -> Vec<u32> {
    let mut repaired = Vec::new();
    for (id, file) in CURSOR_REPAIR_TABLE {
        let visible = cursor_visible_pixels(id);
        if !(0..=1).contains(&visible) {
            continue; // >1 正常；-1 读不到 → 不动它
        }
        if restore_cursor_from_system_file(id, file) {
            log::info!("光标兜底：id {id} 可见像素 {visible} → 用 {file} 显式恢复");
            repaired.push(id);
        } else {
            log::warn!("光标兜底：id {id} 可见像素 {visible}，用 {file} 恢复失败");
        }
    }
    repaired
}

/// SetSystemCursor 是系统级替换，无需补藏。保留空实现兼容外部调用。
pub fn enforce_cursor_hidden() {}

/// 滚轮增量累积器：解决罗技 Options/G Hub 等平滑滚动软件将一次标准
/// 滚轮（WHEEL_DELTA=120）拆成若干小增量（如 30×4）的问题。
/// 小增量直接做 `/120` 整数除法会得 0 → 滚动丢失。
/// 这里对小增量做累积，攒够 120 才发射一个"格"的滚轮事件，余数保留。
static WHEEL_ACCUM_V: AtomicI32 = AtomicI32::new(0);
static WHEEL_ACCUM_H: AtomicI32 = AtomicI32::new(0);

/// 滚轮增量：高 16 位为有符号 delta，累积到整格后返回非零值。
/// 标准增量（±120 的整数倍）直接放行不累积。
fn wheel_delta(ms: &MSLLHOOKSTRUCT, accum: &AtomicI32) -> i32 {
    let raw = (ms.mouseData >> 16) as i16 as i32;
    // 标准增量（±120 的整数倍）：直接放行，不参与累积
    if raw % 120 == 0 {
        return raw / 120;
    }
    // 非标准增量（罗技平滑滚动等）：累积
    let total = accum.fetch_add(raw, Ordering::Relaxed) + raw;
    let clicks = total / 120;
    if clicks != 0 {
        // 减去已发射的整格部分，保留余数（CAS 循环保证原子性）
        accum.fetch_add(-clicks * 120, Ordering::Relaxed);
    }
    clicks
}

fn keyboard_to_payload(wparam: u32, ks: &KBDLLHOOKSTRUCT) -> Option<Payload> {
    let down = match wparam {
        WM_KEYDOWN | WM_SYSKEYDOWN => true,
        WM_KEYUP | WM_SYSKEYUP => false,
        _ => return None,
    };
    Some(Payload::Key {
        key: vk_to_key(ks.vkCode),
        scan: ks.scanCode as u16,
        extended: ks.flags.0 & LLKHF_EXTENDED.0 != 0,
        down,
    })
}

// ---- Windows VK ↔ 抽象键码（keys::Key）映射 ----

const VK_MAP: &[(u32, Key)] = &[
    // 字母 A-Z（0x41..=0x5A）
    (0x41, Key::A),
    (0x42, Key::B),
    (0x43, Key::C),
    (0x44, Key::D),
    (0x45, Key::E),
    (0x46, Key::F),
    (0x47, Key::G),
    (0x48, Key::H),
    (0x49, Key::I),
    (0x4A, Key::J),
    (0x4B, Key::K),
    (0x4C, Key::L),
    (0x4D, Key::M),
    (0x4E, Key::N),
    (0x4F, Key::O),
    (0x50, Key::P),
    (0x51, Key::Q),
    (0x52, Key::R),
    (0x53, Key::S),
    (0x54, Key::T),
    (0x55, Key::U),
    (0x56, Key::V),
    (0x57, Key::W),
    (0x58, Key::X),
    (0x59, Key::Y),
    (0x5A, Key::Z),
    // 数字 0-9（0x30..=0x39）
    (0x30, Key::Digit0),
    (0x31, Key::Digit1),
    (0x32, Key::Digit2),
    (0x33, Key::Digit3),
    (0x34, Key::Digit4),
    (0x35, Key::Digit5),
    (0x36, Key::Digit6),
    (0x37, Key::Digit7),
    (0x38, Key::Digit8),
    (0x39, Key::Digit9),
    // 修饰键
    // WH_KEYBOARD_LL 的 vkCode 通常给出左右侧专用码，不能只认通用码。
    (0x10, Key::Shift),
    (0xA0, Key::Shift),
    (0xA1, Key::Shift),
    (0x11, Key::Ctrl),
    (0xA2, Key::Ctrl),
    (0xA3, Key::Ctrl),
    (0x12, Key::Alt),
    (0xA4, Key::Alt),
    (0xA5, Key::Alt),
    (0x5B, Key::Super),
    (0x5C, Key::Super), // 左/右 Win 键
    // 功能键
    (0x0D, Key::Enter),
    (0x20, Key::Space),
    (0x08, Key::Backspace),
    (0x09, Key::Tab),
    (0x1B, Key::Esc),
    (0x25, Key::ArrowLeft),
    (0x26, Key::ArrowUp),
    (0x27, Key::ArrowRight),
    (0x28, Key::ArrowDown),
    // 导航/编辑键
    (0x2E, Key::Delete),
    (0x24, Key::Home),
    (0x23, Key::End),
    (0x21, Key::PageUp),
    (0x22, Key::PageDown),
    (0x2D, Key::Insert),
    (0x14, Key::CapsLock),
    // 标点符号（中英文输入必备）
    (0xBC, Key::Comma),
    (0xBE, Key::Period),
    (0xBF, Key::Slash),
    (0xBA, Key::Semicolon),
    (0xDE, Key::Quote),
    (0xDB, Key::LBracket),
    (0xDD, Key::RBracket),
    (0xDC, Key::Backslash),
    (0xBD, Key::Minus),
    (0xBB, Key::Equals),
    (0xC0, Key::Backtick),
    (0x70, Key::F1),
    (0x71, Key::F2),
    (0x72, Key::F3),
    (0x73, Key::F4),
    (0x74, Key::F5),
    (0x75, Key::F6),
    (0x76, Key::F7),
    (0x77, Key::F8),
    (0x78, Key::F9),
    (0x79, Key::F10),
    (0x7A, Key::F11),
    (0x7B, Key::F12),
];

/// Windows VK 虚拟键码 → 抽象键码（未覆盖的键透传为 Other）。
pub fn vk_to_key(vk: u32) -> Key {
    VK_MAP
        .iter()
        .find(|(v, _)| *v == vk)
        .map(|(_, k)| *k)
        .unwrap_or(Key::Other(vk))
}

/// 抽象键码 → Windows VK（未覆盖的 Other 透传原始码，其余返回 0 表示丢键）。
pub fn key_to_vk(key: Key) -> u32 {
    match key {
        Key::Other(n) => n,
        k => VK_MAP
            .iter()
            .find(|(_, m)| *m == k)
            .map(|(v, _)| *v)
            .unwrap_or(0),
    }
}

#[derive(Default)]
struct KeyboardState {
    source_modifiers: ModifierState,
    applied_modifiers: ModifierState,
    active: HashMap<Key, ShortcutStroke>,
}

/// 注入器：把协议事件用 SendInput 回放到本机。
pub struct InputInjector {
    keyboard: Mutex<KeyboardState>,
    held_button: AtomicI32,
}

impl InputInjector {
    pub fn new() -> Self {
        Self {
            keyboard: Mutex::new(KeyboardState::default()),
            held_button: AtomicI32::new(-1),
        }
    }

    /// 注入一条事件，返回 SendInput 实际注入的条数（0 = 失败/跳过）。
    /// M1：鼠标坐标按主屏物理像素归一化（多显示器 M2/M4 处理）。
    pub fn inject(&self, event: Payload) -> u32 {
        // 记录最后注入位置（Sink 侧返回判定用；已是本机坐标系）
        if let Payload::MouseMove { x, y, .. } = &event {
            if let Ok(mut p) = LAST_INJECTED.lock() {
                *p = Some((*x, *y));
            }
        }
        let inputs: Vec<INPUT> = match &event {
            Payload::MouseMove { x, y, .. } => mouse_move_inputs(*x, *y),
            Payload::MouseMoveRelative { dx, dy } => mouse_move_relative_inputs(*dx, *dy),
            Payload::MouseButton { button, down } => {
                self.held_button
                    .store(if *down { *button as i32 } else { -1 }, Ordering::Relaxed);
                let mut keyboard = match self.keyboard.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                let desired = map_modifiers(false, keyboard.source_modifiers);
                let mut inputs = sync_windows_modifiers(&mut keyboard, desired);
                inputs.extend(mouse_button_inputs(*button, *down));
                inputs
            }
            Payload::MouseWheel { dx, dy } => {
                let mut keyboard = match self.keyboard.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                let desired = map_modifiers(false, keyboard.source_modifiers);
                let mut inputs = sync_windows_modifiers(&mut keyboard, desired);
                inputs.extend(mouse_wheel_inputs(*dx, *dy));
                inputs
            }
            Payload::Key {
                key,
                scan,
                extended,
                down,
            } => {
                let mut keyboard = match self.keyboard.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                if keyboard.source_modifiers.set(*key, *down) {
                    let desired = map_modifiers(false, keyboard.source_modifiers);
                    sync_windows_modifiers(&mut keyboard, desired)
                } else {
                    let stroke = if *down {
                        let stroke =
                            translate_macos_shortcut_to_windows(keyboard.source_modifiers, *key);
                        keyboard.active.insert(*key, stroke);
                        stroke
                    } else {
                        keyboard.active.remove(key).unwrap_or_else(|| {
                            translate_macos_shortcut_to_windows(keyboard.source_modifiers, *key)
                        })
                    };
                    let restore_after_key_up = !*down
                        && translate_macos_shortcut_to_windows(keyboard.source_modifiers, *key)
                            != stroke;
                    let mut inputs = sync_windows_modifiers(&mut keyboard, stroke.modifiers);
                    // A translated key must use its target VK, not the source scan code.
                    let translated = stroke.key != *key;
                    inputs.extend(key_inputs(
                        stroke.key,
                        if translated { 0 } else { *scan },
                        if translated { false } else { *extended },
                        *down,
                    ));
                    if restore_after_key_up {
                        let desired = map_modifiers(false, keyboard.source_modifiers);
                        inputs.extend(sync_windows_modifiers(&mut keyboard, desired));
                    }
                    inputs
                }
            }
            Payload::Shortcut { shortcut } => {
                let mut keyboard = match self.keyboard.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                let restore = map_modifiers(false, keyboard.source_modifiers);
                let mut inputs = sync_windows_modifiers(&mut keyboard, shortcut.modifiers);
                inputs.extend(key_inputs(shortcut.key, 0, false, true));
                inputs.extend(key_inputs(shortcut.key, 0, false, false));
                inputs.extend(sync_windows_modifiers(&mut keyboard, restore));
                inputs
            }
            other => {
                log::debug!("注入跳过（非输入事件）: {other:?}");
                return 0;
            }
        };
        if inputs.is_empty() {
            return 0;
        }
        let n = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
        if n > 0 && matches!(event, Payload::MouseMoveRelative { .. }) {
            let mut point = POINT::default();
            if unsafe { GetCursorPos(&mut point) }.is_ok() {
                if let Ok(mut p) = LAST_INJECTED.lock() {
                    *p = Some((point.x, point.y));
                }
            }
        }
        log::debug!("注入: {event:?} → SendInput 返回 {n}");
        n
    }

    /// Release remote keys/buttons defensively when ownership changes unexpectedly.
    pub fn reset_keyboard_state(&self) {
        let mut keyboard = match self.keyboard.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let mut inputs = keyboard
            .active
            .values()
            .flat_map(|stroke| key_inputs(stroke.key, 0, false, false))
            .collect::<Vec<_>>();
        *keyboard = KeyboardState::default();
        let held_button = self.held_button.swap(-1, Ordering::Relaxed);
        if (0..=2).contains(&held_button) {
            inputs.extend(mouse_button_inputs(held_button as u8, false));
        }
        for key in [Key::Ctrl, Key::Alt, Key::Shift, Key::Super] {
            inputs.extend(key_inputs(key, 0, false, false));
        }
        if !inputs.is_empty() {
            unsafe {
                SendInput(&inputs, size_of::<INPUT>() as i32);
            }
        }
    }
}

fn sync_windows_modifiers(keyboard: &mut KeyboardState, desired: ModifierState) -> Vec<INPUT> {
    let current = keyboard.applied_modifiers;
    let mut inputs = Vec::new();
    for (key, was_down, should_down) in [
        (Key::Super, current.super_key, desired.super_key),
        (Key::Alt, current.alt, desired.alt),
        (Key::Ctrl, current.ctrl, desired.ctrl),
        (Key::Shift, current.shift, desired.shift),
    ] {
        if was_down && !should_down {
            inputs.extend(key_inputs(key, 0, false, false));
        }
    }
    for (key, was_down, should_down) in [
        (Key::Ctrl, current.ctrl, desired.ctrl),
        (Key::Alt, current.alt, desired.alt),
        (Key::Shift, current.shift, desired.shift),
        (Key::Super, current.super_key, desired.super_key),
    ] {
        if !was_down && should_down {
            inputs.extend(key_inputs(key, 0, false, true));
        }
    }
    keyboard.applied_modifiers = desired;
    inputs
}

fn mouse_move_relative_inputs(dx: i32, dy: i32) -> Vec<INPUT> {
    if dx == 0 && dy == 0 {
        return Vec::new();
    }
    vec![INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }]
}

fn mouse_move_inputs(x: i32, y: i32) -> Vec<INPUT> {
    // 钩子给的 pt 是物理像素坐标；SendInput ABSOLUTE 要求归一化到 0~65535
    let (w, h) = screen_size();
    if w == 0 || h == 0 {
        return Vec::new();
    }
    let dx = (x.clamp(0, w - 1) as f64 * 65535.0 / w as f64).round() as i32;
    let dy = (y.clamp(0, h - 1) as f64 * 65535.0 / h as f64).round() as i32;
    vec![INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }]
}

fn mouse_button_inputs(button: u8, down: bool) -> Vec<INPUT> {
    let flag = match (button, down) {
        (0, true) => MOUSEEVENTF_LEFTDOWN,
        (0, false) => MOUSEEVENTF_LEFTUP,
        (1, true) => MOUSEEVENTF_RIGHTDOWN,
        (1, false) => MOUSEEVENTF_RIGHTUP,
        (2, true) => MOUSEEVENTF_MIDDLEDOWN,
        (2, false) => MOUSEEVENTF_MIDDLEUP,
        _ => {
            log::warn!("未知鼠标键: {button}");
            return Vec::new();
        }
    };
    vec![INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: flag,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }]
}

fn mouse_wheel_inputs(dx: i32, dy: i32) -> Vec<INPUT> {
    // 协议按"格"传，注入时还原为 Windows delta（一格 = 120，放高 16 位）
    let to_delta = |clicks: i32| ((clicks * 120) as u32) << 16;
    let mut out = Vec::new();
    if dy != 0 {
        out.push(INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: to_delta(dy),
                    dwFlags: MOUSEEVENTF_WHEEL,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }
    if dx != 0 {
        out.push(INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: to_delta(dx),
                    dwFlags: MOUSEEVENTF_HWHEEL,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }
    out
}

fn key_inputs(key: Key, scan: u16, extended: bool, down: bool) -> Vec<INPUT> {
    let vk = key_to_vk(key);
    if vk == 0 {
        log::warn!("忽略无法映射到 VK 的键: {key:?}");
        return Vec::new();
    }
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    vec![INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk as u16),
                wScan: scan,
                time: 0,
                dwFlags: flags,
                dwExtraInfo: 0,
            },
        },
    }]
}

/// 主屏物理像素尺寸（跨屏判定用；多显示器 M4 处理）。
pub fn screen_size() -> (i32, i32) {
    unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) }
}

/// 光标跳转（跨屏回绕用）。物理像素坐标。
pub fn warp_cursor(x: i32, y: i32) {
    unsafe {
        let _ = SetCursorPos(x, y);
    }
}

/// 跨屏触发时 Windows 不再回绕本机光标。隐藏光标留在出口边，后续移动直接读取
/// Raw Input 相对 delta；因此没有 SetCursorPos 产生的旧绝对帧，也不受屏幕边缘钳制。
pub fn warp_cursor_cross(_x: i32, _y: i32) {}

// ======================== M3：剪贴板 + 拖拽检测 ========================

use crate::platform::{ClipboardContent, ClipboardWatcherHandle};

/// Exact Windows clipboard revision produced by Ruiss. A boolean can accidentally suppress
/// the user's next copy when clipboard notifications are delayed or coalesced.
static LOCAL_CLIPBOARD_SEQUENCE: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0);

fn remember_local_clipboard_sequence() {
    let sequence = unsafe { GetClipboardSequenceNumber() };
    LOCAL_CLIPBOARD_SEQUENCE.store(sequence, Ordering::Release);
}

/// 这条 WM_CLIPBOARDUPDATE 是否来自本机自己的写入？
/// 剪贴板序列号全局单调递增：本机写入产生的通知，其序列号不会超过我们记录下的
/// 那次写入；外部程序复制必然产生更大的序列号。因此 `current <= local` 既能吞掉
/// 自己写入的回声（一次写入会产生多条通知），又不会误吞用户真实的复制。
fn clipboard_notification_is_local(current: u32, local: u32) -> bool {
    current != 0 && local != 0 && current <= local
}

/// 结合已记录的本地写入序列号判断，并在确认外部复制发生后让本地标记失效。
fn should_ignore_clipboard_notification(current: u32) -> bool {
    let local = LOCAL_CLIPBOARD_SEQUENCE.load(Ordering::Acquire);
    if clipboard_notification_is_local(current, local) {
        return true;
    }
    if current != 0 && local != 0 {
        // 外部复制已经发生，本机写入标记不再有效
        LOCAL_CLIPBOARD_SEQUENCE.store(0, Ordering::Release);
    }
    false
}

/// 读当前剪贴板内容（优先级 files > image > text）。读不出返回 Empty。
pub fn clipboard_read() -> ClipboardContent {
    try_read_clipboard().unwrap_or(ClipboardContent::Empty)
}

fn try_read_clipboard() -> Option<ClipboardContent> {
    unsafe {
        if OpenClipboard(None).is_err() {
            return None;
        }
        let result = read_inner();
        let _ = CloseClipboard();
        Some(result)
    }
}

unsafe fn read_inner() -> ClipboardContent {
    // 文件优先
    {
        if let Ok(h) = GetClipboardData(CF_HDROP.0 as u32) {
            if let Some(files) = read_hdrop(h.0 as *mut c_void) {
                if !files.is_empty() {
                    return ClipboardContent::Files(files);
                }
            }
        }
    }
    // 图片：优先 CF_PNG（注册格式 "PNG"），否则 CF_DIB
    let png_fmt = RegisterClipboardFormatW(w!("PNG"));
    if png_fmt != 0 {
        if let Ok(h) = GetClipboardData(png_fmt) {
            if let Some(png) = read_global_bytes(h.0 as *mut c_void) {
                return ClipboardContent::Image(png);
            }
        }
    }
    if let Ok(h) = GetClipboardData(CF_DIB.0 as u32) {
        if let Some(png) = dib_to_png(h.0 as *mut c_void) {
            return ClipboardContent::Image(png);
        }
    }
    // 文本
    if let Ok(h) = GetClipboardData(CF_UNICODETEXT.0 as u32) {
        if let Some(s) = read_global_string(h.0 as *mut c_void) {
            return ClipboardContent::Text(s);
        }
    }
    ClipboardContent::Empty
}

/// 读取 CF_HDROP 文件列表。
unsafe fn read_hdrop(hdrop: *mut c_void) -> Option<Vec<String>> {
    let h = windows::Win32::UI::Shell::HDROP(hdrop);
    let count = DragQueryFileW(h, 0xFFFFFFFF, None);
    if count == 0 {
        return Some(Vec::new());
    }
    let mut files = Vec::with_capacity(count as usize);
    for i in 0..count {
        let len = DragQueryFileW(h, i, None);
        if len == 0 {
            continue;
        }
        let mut buf = vec![0u16; (len + 1) as usize];
        DragQueryFileW(h, i, Some(buf.as_mut_slice()));
        if let Some(nul) = buf.iter().position(|&c| c == 0) {
            buf.truncate(nul);
        }
        files.push(String::from_utf16_lossy(&buf));
    }
    Some(files)
}

/// 剪贴板 HGLOBAL 单块最多读多少字节（与图片解码上限一致）。
const MAX_HGLOBAL_READ: usize = 256 * 1024 * 1024;

/// 从 `ptr` 起按 `claimed` 字节做一次“不会崩”的拷贝：分块 ReadProcessMemory（读自己进程），
/// 遇到不可读页只会失败并返回 None，不会像 memcpy 那样把进程带走。
/// 只有整块 `claimed` 字节都能读到才返回 Some，读到多少算多少的“半截数据”一律丢弃。
unsafe fn copy_readable_block(ptr: *const c_void, claimed: usize) -> Option<Vec<u8>> {
    if ptr.is_null() || claimed == 0 || claimed > MAX_HGLOBAL_READ {
        return None;
    }
    let mut buf: Vec<u8> = vec![0u8; claimed];
    let proc = GetCurrentProcess();
    let mut read = 0usize;
    while read < claimed {
        let want = (claimed - read).min(1 << 20);
        let mut got = 0usize;
        let ok = ReadProcessMemory(
            proc,
            (ptr as *const u8).add(read) as *const c_void,
            buf[read..].as_mut_ptr() as *mut c_void,
            want,
            Some(&mut got),
        )
        .is_ok();
        if !ok || got == 0 {
            break;
        }
        read += got;
    }
    if read == claimed {
        Some(buf)
    } else {
        log::warn!(
            "[CLIPBOARD] HGLOBAL 声称 {claimed} 字节但只有 {read} 字节可读，丢弃该块（GlobalSize 越界保护）"
        );
        None
    }
}

/// 从剪贴板 HGLOBAL 安全拷出字节副本。
///
/// 不能直接 `from_raw_parts(GlobalLock(h), GlobalSize(h))` + `to_vec()`：
/// 2026-12-26 的崩溃（Windows Application Error 0xc0000005 @ msvcrt!memcpy+0x1c0，
/// 栈：clip_wnd_proc → read_inner → 本函数）里 `GlobalSize` 返回 0x11FA5D，
/// 但该块只到 +0xDF010 就已不可读，memcpy 读越界直接杀掉进程
/// （12-25 的两次崩溃是同一故障桶 1907396959360191282）。
/// 这里改成先按 GlobalSize 申请、再用 ReadProcessMemory 分块拷；
/// 拿不满就丢弃该块，绝不把不可信长度交给 memcpy。
unsafe fn read_hglobal_bytes(h: *mut c_void) -> Option<Vec<u8>> {
    let hgl = HGLOBAL(h);
    let ptr = GlobalLock(hgl);
    if ptr.is_null() {
        return None;
    }
    let claimed = GlobalSize(hgl);
    let data = copy_readable_block(ptr, claimed);
    let _ = GlobalUnlock(hgl);
    data
}

/// 读取全局内存为字节 Vec。
unsafe fn read_global_bytes(h: *mut c_void) -> Option<Vec<u8>> {
    read_hglobal_bytes(h)
}

/// 读取全局内存为 UTF-16 String（先按字节安全拷出，再按 u16 解码，避免把不可信指针
/// 直接当成 &[u16] 去解引用）。
unsafe fn read_global_string(h: *mut c_void) -> Option<String> {
    let bytes = read_hglobal_bytes(h)?;
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let end = units.iter().position(|&c| c == 0).unwrap_or(units.len());
    Some(String::from_utf16_lossy(&units[..end]))
}

/// CF_DIB（BITMAPINFOHEADER + 像素）→ PNG 字节。
unsafe fn dib_to_png(h: *mut c_void) -> Option<Vec<u8>> {
    let data = read_hglobal_bytes(h)?;
    dib_bytes_to_png(&data)
}

/// BITMAPINFOHEADER(40B) + 像素 → PNG。
/// 支持 24bit(BGR)/32bit(BGRA) bottom-up 与 top-down。
fn dib_bytes_to_png(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 40 {
        return None;
    }
    let bi_width = i32::from_le_bytes(data[4..8].try_into().ok()?);
    let bi_height_raw = i32::from_le_bytes(data[8..12].try_into().ok()?);
    let bi_bit_count = u16::from_le_bytes(data[14..16].try_into().ok()?);
    let _bi_compression = u32::from_le_bytes(data[16..20].try_into().ok()?);

    let width = bi_width as u32;
    let top_down = bi_height_raw < 0;
    let height = bi_height_raw.unsigned_abs();

    let bytes_per_pixel = match bi_bit_count {
        24 => 3,
        32 => 4,
        _ => return None,
    };
    let row_size = ((bi_bit_count as usize * width as usize + 31) / 32) * 4; // 4 字节对齐
    let pixels_offset = 40usize;
    if data.len() < pixels_offset + row_size * height as usize {
        return None;
    }

    let mut rgba = vec![0u8; (width * height * 4) as usize];
    for y in 0..height as usize {
        let src_row = if top_down { y } else { height as usize - 1 - y };
        let dst_row = y;
        let src_start = pixels_offset + src_row * row_size;
        for x in 0..width as usize {
            let s = src_start + x * bytes_per_pixel;
            let b = data[s];
            let g = data[s + 1];
            let r = data[s + 2];
            let a = if bytes_per_pixel == 4 {
                data[s + 3]
            } else {
                255
            };
            let d = (dst_row * width as usize + x) * 4;
            rgba[d] = r;
            rgba[d + 1] = g;
            rgba[d + 2] = b;
            rgba[d + 3] = a;
        }
    }

    let mut out = Vec::with_capacity((width * height) as usize * 4);
    {
        let mut enc = png::Encoder::new(&mut out, width, height);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().ok()?;
        writer.write_image_data(&rgba).ok()?;
    }
    Some(out)
}

// A real owner is required after EmptyClipboard. OpenClipboard(NULL) leaves
// ownership NULL, so SetClipboardData may fail. Keep the temporary owner alive
// through CloseClipboard and retry when another application briefly holds it.
struct ClipboardWriteGuard(HWND);

impl ClipboardWriteGuard {
    unsafe fn open() -> Option<Self> {
        let owner = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            w!("STATIC"),
            w!("RuissClipboardWriter"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            None,
            None,
        )
        .ok()?;
        for _ in 0..20 {
            if OpenClipboard(owner).is_ok() {
                return Some(Self(owner));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        log::error!("[CLIPBOARD] clipboard remained locked; unable to publish received content");
        let _ = DestroyWindow(owner);
        None
    }
}

impl Drop for ClipboardWriteGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
            let _ = DestroyWindow(self.0);
        }
    }
}

pub fn clipboard_write_text(text: &str) {
    unsafe {
        let Some(_clipboard) = ClipboardWriteGuard::open() else {
            return;
        };
        let _ = EmptyClipboard();
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        wide.push(0);
        let bytes = wide.align_to::<u8>().1; // u16 → bytes
        if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, bytes.len()) {
            let ptr = GlobalLock(hmem);
            if !ptr.is_null() {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len());
                let _ = GlobalUnlock(hmem);
                let _ = SetClipboardData(
                    CF_UNICODETEXT.0 as u32,
                    windows::Win32::Foundation::HANDLE(hmem.0),
                );
            }
        }
        remember_local_clipboard_sequence();
    }
}

/// 写 PNG 图片到剪贴板（写入 CF_DIB + CF_PNG，兼容性最好）。
pub fn clipboard_write_image(png_bytes: &[u8]) {
    let dib = png_to_dib(png_bytes);
    unsafe {
        let Some(_clipboard) = ClipboardWriteGuard::open() else {
            return;
        };
        let _ = EmptyClipboard();
        // 解码 PNG → RGBA → CF_DIB
        if let Some(dib) = dib {
            if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, dib.len()) {
                let ptr = GlobalLock(hmem);
                if !ptr.is_null() {
                    std::ptr::copy_nonoverlapping(dib.as_ptr(), ptr as *mut u8, dib.len());
                    let _ = GlobalUnlock(hmem);
                    let _ = SetClipboardData(
                        CF_DIB.0 as u32,
                        windows::Win32::Foundation::HANDLE(hmem.0),
                    );
                }
            }
        }
        // 同时写 CF_PNG（注册格式 "PNG"），方便对端直接取 PNG
        let png_fmt = RegisterClipboardFormatW(w!("PNG"));
        if png_fmt != 0 {
            if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, png_bytes.len()) {
                let ptr = GlobalLock(hmem);
                if !ptr.is_null() {
                    std::ptr::copy_nonoverlapping(
                        png_bytes.as_ptr(),
                        ptr as *mut u8,
                        png_bytes.len(),
                    );
                    let _ = GlobalUnlock(hmem);
                    let _ = SetClipboardData(png_fmt, windows::Win32::Foundation::HANDLE(hmem.0));
                }
            }
        }
        remember_local_clipboard_sequence();
    }
}

pub fn clipboard_clear() {
    unsafe {
        let Some(_clipboard) = ClipboardWriteGuard::open() else {
            return;
        };
        let _ = EmptyClipboard();
        remember_local_clipboard_sequence();
    }
}

/// PNG → CF_DIB（BITMAPINFOHEADER 32bit BGRA bottom-up + 像素）。
fn png_to_dib(png_bytes: &[u8]) -> Option<Vec<u8>> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    decoder.set_limits(png::Limits {
        bytes: 256 * 1024 * 1024,
    });
    let mut reader = decoder.read_info().ok()?;
    let width = reader.info().width;
    let height = reader.info().height;
    let pixel_bytes = width.checked_mul(height)?.checked_mul(4)?;
    if width > i32::MAX as u32 || height > i32::MAX as u32 || pixel_bytes > 256 * 1024 * 1024 {
        return None;
    }
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    if info.bit_depth != png::BitDepth::Eight {
        return None;
    }
    let channels = match info.color_type {
        png::ColorType::Rgba => 4,
        png::ColorType::Rgb => 3,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Grayscale => 1,
        png::ColorType::Indexed => return None, // EXPAND removes palette indices.
    };
    let mut dib = Vec::with_capacity(40 + pixel_bytes as usize);
    dib.extend_from_slice(&40u32.to_le_bytes());
    dib.extend_from_slice(&(width as i32).to_le_bytes());
    dib.extend_from_slice(&(height as i32).to_le_bytes());
    dib.extend_from_slice(&1u16.to_le_bytes());
    dib.extend_from_slice(&32u16.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&pixel_bytes.to_le_bytes());
    dib.extend_from_slice(&[0; 16]);
    for row in buf[..info.buffer_size()]
        .chunks_exact(width as usize * channels)
        .rev()
    {
        for pixel in row.chunks_exact(channels) {
            let rgba = match channels {
                4 => [pixel[2], pixel[1], pixel[0], pixel[3]],
                3 => [pixel[2], pixel[1], pixel[0], 255],
                2 => [pixel[0], pixel[0], pixel[0], pixel[1]],
                _ => [pixel[0], pixel[0], pixel[0], 255],
            };
            dib.extend_from_slice(&rgba);
        }
    }
    Some(dib)
}

/// 写文件路径列表到剪贴板（CF_HDROP）。
pub fn clipboard_write_files(paths: &[String]) -> Result<(), String> {
    if paths.is_empty() {
        return Err("没有可粘贴的文件".into());
    }
    unsafe {
        let _clipboard = ClipboardWriteGuard::open().ok_or("文件已收到，但剪贴板被其他应用占用")?;
        let hmem = RemoteDragDataObject::hdrop(paths).map_err(|e| e.to_string())?;
        let result = EmptyClipboard().and_then(|_| {
            SetClipboardData(
                CF_HDROP.0 as u32,
                windows::Win32::Foundation::HANDLE(hmem.0),
            )
        });
        if let Err(error) = result {
            let _ = windows::Win32::Foundation::GlobalFree(hmem);
            return Err(format!("文件已收到，但写入剪贴板失败: {error}"));
        }
        remember_local_clipboard_sequence();
        Ok(())
    }
}

/// 鼠标左键是否按下（拖拽跨屏检测用）。
pub fn is_left_button_down() -> bool {
    unsafe { (GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16) & 0x8000 != 0 }
}

/// 取走最近一次 OLE 文件拖拽进入跨屏边缘时捕获的路径。
/// 有效期 15 秒：跨屏触发在边缘停留 150ms 后立即发生，15 秒覆盖用户在边缘
/// 犹豫、来回微移等场景；DragOver 期间时间戳会持续刷新，不会过期。
pub fn take_drag_paths() -> Vec<String> {
    let mut pending = PENDING_DRAG_PATHS.lock().unwrap_or_else(|e| e.into_inner());
    match pending.take() {
        Some((at, paths)) if at.elapsed() <= Duration::from_secs(15) => {
            EDGE_DROP_HANDOFF.store(true, Ordering::Release);
            paths
        }
        _ => Vec::new(),
    }
}

#[implement(IDropTarget)]
struct EdgeDropTarget;

impl windows::Win32::System::Ole::IDropTarget_Impl for EdgeDropTarget_Impl {
    fn DragEnter(
        &self,
        data: Option<&IDataObject>,
        _keys: MODIFIERKEYS_FLAGS,
        _point: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        let paths = data.and_then(read_data_object_files).unwrap_or_default();
        let has_paths = !paths.is_empty();
        *PENDING_DRAG_PATHS.lock().unwrap_or_else(|e| e.into_inner()) =
            has_paths.then(|| (Instant::now(), paths));
        // The edge window is a hand-off target, not an error target. Returning NONE here
        // makes Explorer replace the normal file drag cursor with the prohibited cursor
        // during the 150 ms crossover dwell. Advertise COPY while a real CF_HDROP payload
        // is present; Ruiss still cancels the source OLE session before any local Drop.
        unsafe {
            *effect = edge_probe_effect(has_paths);
        }
        Ok(())
    }

    fn DragOver(
        &self,
        _keys: MODIFIERKEYS_FLAGS,
        _point: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        // 光标停在探针上时持续刷新记录时间戳：用户在边缘犹豫/来回微移时，
        // 路径不因有效期窗口而过期（跨屏触发那一刻才采样）。
        let has_paths = if let Ok(mut pending) = PENDING_DRAG_PATHS.lock() {
            if let Some(entry) = pending.as_mut() {
                entry.0 = Instant::now();
                true
            } else {
                false
            }
        } else {
            false
        };
        unsafe {
            *effect = edge_probe_effect(has_paths);
        }
        Ok(())
    }

    fn DragLeave(&self) -> windows::core::Result<()> {
        if !EDGE_DROP_HANDOFF.load(Ordering::Acquire) {
            // Do not let a later ordinary left-button crossover reuse an earlier drag's paths.
            *PENDING_DRAG_PATHS.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
        Ok(())
    }

    fn Drop(
        &self,
        _data: Option<&IDataObject>,
        _keys: MODIFIERKEYS_FLAGS,
        _point: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        let handed_off = EDGE_DROP_HANDOFF.swap(false, Ordering::AcqRel);
        unsafe {
            *effect = edge_probe_effect(handed_off);
        }
        Ok(())
    }
}

fn edge_probe_effect(has_file_paths: bool) -> DROPEFFECT {
    if has_file_paths {
        DROPEFFECT_COPY
    } else {
        DROPEFFECT_NONE
    }
}

fn read_data_object_files(data: &IDataObject) -> Option<Vec<String>> {
    unsafe {
        let format = FORMATETC {
            cfFormat: CF_HDROP.0 as u16,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0 as u32,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };
        let mut medium = data.GetData(&format).ok()?;
        let result = read_hdrop(medium.u.hGlobal.0 as *mut c_void);
        ReleaseStgMedium(&mut medium);
        result
    }
}

/// 在出屏边缘放一个 2px 透明 OLE 目标。拖拽源进入时只读取路径，不接受 Drop，
/// 因而用户仍可继续跨过边缘，实际文件由 Ruiss 传输协议发送。
pub fn start_drag_path_probe() {
    if DRAG_PROBE_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || unsafe {
        if OleInitialize(None).is_err() {
            DRAG_PROBE_STARTED.store(false, Ordering::SeqCst);
            log::warn!("[DRAG] OLE 初始化失败，Windows 原生拖拽不可用");
            return;
        }
        let class = w!("RuissDragEdgeWindow");
        let Some(hinst) = GetModuleHandleW(None).ok().map(HINSTANCE::from) else {
            DRAG_PROBE_STARTED.store(false, Ordering::SeqCst);
            OleUninitialize();
            return;
        };
        unsafe extern "system" fn drag_edge_wnd_proc(
            hwnd: HWND,
            msg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        let wc = WNDCLASSW {
            lpfnWndProc: Some(drag_edge_wnd_proc),
            hInstance: hinst,
            lpszClassName: class,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
        let (width, height) = screen_size();
        let target: IDropTarget = EdgeDropTarget.into();
        let mut windows = Vec::new();
        for (index, x) in [0, width.saturating_sub(2)].into_iter().enumerate() {
            let title = if index == 0 {
                w!("RuissDragLeft")
            } else {
                w!("RuissDragRight")
            };
            match CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                class,
                title,
                WS_POPUP,
                x,
                0,
                2,
                height,
                None,
                None,
                hinst,
                None,
            ) {
                Ok(hwnd) => {
                    let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 1, LWA_ALPHA);
                    if RegisterDragDrop(hwnd, &target).is_ok() {
                        let _ = ShowWindow(hwnd, SW_SHOWNA);
                        windows.push(hwnd);
                    } else {
                        let _ = DestroyWindow(hwnd);
                    }
                }
                Err(e) => log::warn!("[DRAG] 创建 Windows 边缘拖拽探针失败: {e}"),
            }
        }
        if windows.is_empty() {
            DRAG_PROBE_STARTED.store(false, Ordering::SeqCst);
            log::warn!("[DRAG] Windows OLE 边缘探针未能启用");
        } else {
            log::info!("[DRAG] Windows 原生文件拖拽探针已启用");
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        for hwnd in windows {
            let _ = RevokeDragDrop(hwnd);
            let _ = DestroyWindow(hwnd);
        }
        let _ = UnregisterClassW(class, hinst);
        OleUninitialize();
    });
}

pub fn cancel_local_drag() {
    // Complete Explorer's source-side OLE loop at the edge probe. Esc cancels the loop and
    // makes Windows show the prohibited cursor/return animation during hand-off. The target's
    // Drop method consumes this synthetic up as COPY; the real physical up is still forwarded
    // later to the peer and ends its native drag session.
    let input = [INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dwFlags: MOUSEEVENTF_LEFTUP,
                ..Default::default()
            },
        },
    }];
    unsafe {
        SendInput(&input, size_of::<INPUT>() as i32);
    }
}

struct RemoteDragReady {
    requested: bool,
    result: Option<Result<Vec<String>, String>>,
}

type RemoteReady = Arc<(Mutex<RemoteDragReady>, Condvar)>;
static REMOTE_DRAGS: OnceLock<Mutex<HashMap<String, RemoteReady>>> = OnceLock::new();

#[implement(windows::Win32::System::Com::IDataObject)]
struct RemoteDragDataObject {
    id: String,
    ready: RemoteReady,
    callback: Arc<dyn Fn(super::RemoteFileDragEvent) + Send + Sync>,
}

impl RemoteDragDataObject {
    fn supported(format: *const FORMATETC) -> bool {
        unsafe {
            format.as_ref().is_some_and(|f| {
                f.cfFormat == CF_HDROP.0
                    && f.dwAspect == DVASPECT_CONTENT.0 as u32
                    && (f.tymed & TYMED_HGLOBAL.0 as u32) != 0
            })
        }
    }

    fn wait_for_paths(&self) -> windows::core::Result<Vec<String>> {
        let (lock, cv) = &*self.ready;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        if !state.requested {
            state.requested = true;
            (self.callback)(super::RemoteFileDragEvent::DataRequested(self.id.clone()));
        }
        // 有界等待：这条 GetData 是在 OLE 的 DoDragDrop 模态循环里被调用的，
        // 而那个线程此时正持有 SetCapture。如果对端一直不给数据（卡死、会话丢失），
        // 无限等待会让 SetCapture 永远不释放——本机所有鼠标点击都送不到任何窗口，
        // 表现就是"鼠标点不动/找不到"。超时后返回错误让 OLE 结束这次拖拽，
        // 把捕获交还系统（大文件传输留足 5 分钟余量）。
        let deadline = Instant::now() + Duration::from_secs(300);
        while state.result.is_none() {
            let now = Instant::now();
            if now >= deadline {
                log::error!("[DRAG] 等待对端拖拽数据超时，结束本次合成拖拽以释放鼠标捕获");
                return Err(WinError::new(E_NOTIMPL, "remote drag timed out"));
            }
            let (next, _timeout) = cv
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            state = next;
        }
        match state.result.clone().unwrap() {
            Ok(paths) if !paths.is_empty() => Ok(paths),
            Ok(_) => Err(WinError::new(E_NOTIMPL, "remote drag has no files")),
            Err(error) => Err(WinError::new(E_NOTIMPL, error)),
        }
    }

    fn hdrop(paths: &[String]) -> windows::core::Result<HGLOBAL> {
        let mut names = Vec::<u16>::new();
        for path in paths {
            names.extend(path.encode_utf16());
            names.push(0);
        }
        names.push(0);
        let header = 20usize;
        let total = header + names.len() * 2;
        unsafe {
            let memory = GlobalAlloc(GMEM_MOVEABLE, total)?;
            let ptr = GlobalLock(memory);
            if ptr.is_null() {
                return Err(WinError::from_win32());
            }
            let bytes = std::slice::from_raw_parts_mut(ptr as *mut u8, total);
            bytes.fill(0);
            bytes[0..4].copy_from_slice(&(header as u32).to_le_bytes());
            bytes[16..20].copy_from_slice(&1u32.to_le_bytes());
            std::ptr::copy_nonoverlapping(
                names.as_ptr() as *const u8,
                bytes[header..].as_mut_ptr(),
                names.len() * 2,
            );
            // 注意：这里不能写 `GlobalUnlock(memory)?`。MSDN 明确：
            // "If the memory object is unlocked after decrementing the lock count,
            //  the function returns zero and GetLastError returns NO_ERROR."
            // 即"锁计数减到 0"这种正常成功恰恰返回 0(FALSE) 且 LastError=0，
            // windows-rs 会把它转成 Err(0x00000000)（显示为"操作成功完成。"），
            // 于是每次构造 CF_HDROP 都必然失败——剪贴板文件粘贴和跨屏拖拽一起挂掉。
            // 本文件其余 12 处 GlobalUnlock 也都是 `let _ =` 忽略返回值。
            let _ = GlobalUnlock(memory);
            Ok(memory)
        }
    }
}

impl IDataObject_Impl for RemoteDragDataObject_Impl {
    fn GetData(&self, format: *const FORMATETC) -> windows::core::Result<STGMEDIUM> {
        if !RemoteDragDataObject::supported(format) {
            return Err(WinError::new(DV_E_FORMATETC, "unsupported drag format"));
        }
        Ok(STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 {
                hGlobal: RemoteDragDataObject::hdrop(&self.wait_for_paths()?)?,
            },
            pUnkForRelease: std::mem::ManuallyDrop::new(None),
        })
    }
    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> windows::core::Result<()> {
        Err(WinError::new(DV_E_FORMATETC, "unsupported drag format"))
    }
    fn QueryGetData(&self, format: *const FORMATETC) -> HRESULT {
        if RemoteDragDataObject::supported(format) {
            S_OK
        } else {
            DV_E_FORMATETC
        }
    }
    fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, out: *mut FORMATETC) -> HRESULT {
        unsafe {
            if let Some(out) = out.as_mut() {
                out.ptd = std::ptr::null_mut();
            }
        }
        E_NOTIMPL
    }
    fn SetData(
        &self,
        _: *const FORMATETC,
        _: *const STGMEDIUM,
        _: BOOL,
    ) -> windows::core::Result<()> {
        Err(WinError::new(E_NOTIMPL, ""))
    }
    fn EnumFormatEtc(&self, _: u32) -> windows::core::Result<IEnumFORMATETC> {
        Err(WinError::new(E_NOTIMPL, ""))
    }
    fn DAdvise(
        &self,
        _: *const FORMATETC,
        _: u32,
        _: Option<&IAdviseSink>,
    ) -> windows::core::Result<u32> {
        Err(WinError::new(OLE_E_ADVISENOTSUPPORTED, ""))
    }
    fn DUnadvise(&self, _: u32) -> windows::core::Result<()> {
        Err(WinError::new(OLE_E_ADVISENOTSUPPORTED, ""))
    }
    fn EnumDAdvise(&self) -> windows::core::Result<IEnumSTATDATA> {
        Err(WinError::new(OLE_E_ADVISENOTSUPPORTED, ""))
    }
}

#[implement(windows::Win32::System::Ole::IDropSource)]
struct RemoteDropSource {
    started: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    ready: RemoteReady,
}

impl IDropSource_Impl for RemoteDropSource_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        if let Some(started) = self
            .started
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = started.send(());
        }
        let cancelled = self
            .ready
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .result
            .as_ref()
            .is_some_and(|r| r.is_err());
        if escape.as_bool() || cancelled {
            DRAGDROP_S_CANCEL
        } else if (keys & MK_LBUTTON) == MODIFIERKEYS_FLAGS(0) {
            DRAGDROP_S_DROP
        } else {
            S_OK
        }
    }
    fn GiveFeedback(&self, _: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

/// Create a nearly transparent source under the pointer. An invisible background
/// window cannot capture input outside its bounds (SetCapture's foreground rule).
/// 窗口类进程级注册，重复注册失败可忽略（类已存在时窗口仍可创建）。
unsafe fn create_drag_capture_window() -> HWND {
    let class = w!("RuissDragCapture");
    let Some(hinst) = GetModuleHandleW(None).ok().map(HINSTANCE::from) else {
        return HWND::default();
    };
    unsafe extern "system" fn drag_capture_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
    let wc = WNDCLASSW {
        lpfnWndProc: Some(drag_capture_wnd_proc),
        hInstance: hinst,
        lpszClassName: class,
        ..Default::default()
    };
    let _ = RegisterClassW(&wc);
    let mut point = POINT::default();
    let _ = GetCursorPos(&mut point);
    match CreateWindowExW(
        WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_TOPMOST,
        class,
        w!("RuissDragCapture"),
        WS_POPUP,
        point.x - 1,
        point.y - 1,
        3,
        3,
        None,
        None,
        hinst,
        None,
    ) {
        Ok(hwnd) => {
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 1, LWA_ALPHA);
            let _ = ShowWindow(hwnd, SW_SHOWNA);
            hwnd
        }
        Err(error) => {
            log::warn!("[DRAG] 创建拖拽捕获窗口失败: {error}");
            HWND::default()
        }
    }
}

/// 给合成拖拽挂一个文件类型图标拖影（IDragSourceHelper::InitializeFromBitmap）。
/// 失败只降级为系统默认光标，不影响拖拽本体。
unsafe fn attach_drag_image(data: &IDataObject, first_name: Option<&str>) {
    let Some(name) = first_name else {
        return;
    };
    // 目标机没有实体文件；SHGFI_USEFILEATTRIBUTES 让 SHGetFileInfoW 按扩展名
    // 从注册表解析类型图标。
    let pseudo_path = format!(".\\{name}");
    let mut shfi = SHFILEINFOW::default();
    let ok = SHGetFileInfoW(
        &HSTRING::from(pseudo_path),
        Default::default(),
        Some(&mut shfi),
        size_of::<SHFILEINFOW>() as u32,
        SHGFI_FLAGS(SHGFI_ICON.0 | SHGFI_LARGEICON.0 | SHGFI_USEFILEATTRIBUTES.0),
    );
    if ok == 0 || shfi.hIcon.is_invalid() {
        log::debug!("[DRAG] 无法获取拖拽图标: {name}");
        return;
    }
    let hdc_screen = GetDC(None);
    if hdc_screen.is_invalid() {
        log::warn!("[DRAG] 获取屏幕 DC 失败");
        return;
    }
    let hdc_mem = CreateCompatibleDC(hdc_screen);
    if hdc_mem.is_invalid() {
        log::warn!("[DRAG] 创建内存 DC 失败");
        ReleaseDC(None, hdc_screen);
        return;
    }
    let bitmap = CreateCompatibleBitmap(hdc_screen, 32, 32);
    if bitmap.is_invalid() {
        log::warn!("[DRAG] 创建拖拽图像位图失败");
        DeleteDC(hdc_mem);
        ReleaseDC(None, hdc_screen);
        return;
    }
    let old = SelectObject(hdc_mem, HGDIOBJ(bitmap.0));
    let _ = DrawIconEx(hdc_mem, 0, 0, shfi.hIcon, 32, 32, 0, None, DI_NORMAL);
    SelectObject(hdc_mem, old);
    DeleteDC(hdc_mem);
    ReleaseDC(None, hdc_screen);
    let _ = DestroyIcon(shfi.hIcon);
    // COLOR_WINDOW(5) 作透明 key 色：与系统窗口底色一致的像素被透明打洞。
    let mut image = SHDRAGIMAGE::default();
    image.sizeDragImage = SIZE { cx: 32, cy: 32 };
    image.ptOffset = POINT { x: 16, y: 16 };
    image.hbmpDragImage = bitmap;
    image.crColorKey = COLORREF(GetSysColor(SYS_COLOR_INDEX(5)));
    let helper: IDragSourceHelper =
        match CoCreateInstance(&CLSID_DragDropHelper, None, CLSCTX_INPROC_SERVER) {
            Ok(helper) => helper,
            Err(error) => {
                log::warn!("[DRAG] 创建 IDragSourceHelper 失败: {error}");
                return;
            }
        };
    if let Err(error) = helper.InitializeFromBitmap(&image, data) {
        log::warn!("[DRAG] 初始化拖拽图像失败: {error}");
    }
}

/// 拖拽捕获窗口的 RAII 守卫：无论 DoDragDrop 正常返回、提前失败还是内部 panic，
/// 都必须把 SetCapture 交还系统并销毁窗口——否则本机鼠标点击会一直被路由到这个
/// 隐形窗口（用户表现为"鼠标点不动 / 找不到"）。
struct DragCaptureGuard(Option<HWND>, HWND);

impl Drop for DragCaptureGuard {
    fn drop(&mut self) {
        if let Some(hwnd) = self.0.take() {
            unsafe {
                let _ = ReleaseCapture();
                let input = [INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dwFlags: MOUSEEVENTF_LEFTUP,
                            ..Default::default()
                        },
                    },
                }];
                SendInput(&input, size_of::<INPUT>() as i32);
                use windows::Win32::UI::WindowsAndMessaging::{
                    GetForegroundWindow, SetForegroundWindow,
                };
                if GetForegroundWindow() == hwnd && !self.1 .0.is_null() {
                    let _ = SetForegroundWindow(self.1);
                }
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}

pub fn start_remote_file_drag(
    id: String,
    roots: Vec<crate::core::protocol::TransferRoot>,
    callback: Arc<dyn Fn(super::RemoteFileDragEvent) + Send + Sync>,
) -> Result<()> {
    // 成功路径原来完全没有日志：拖拽不工作时无法判断"对端到底有没有发起拖拽、
    // 本机有没有开始合成拖拽"。这行是排查跨屏拖拽的第一落点。
    log::info!(
        "[DRAG] 收到远端拖拽 id={id} roots={} 项 → 开始合成拖拽",
        roots.len()
    );
    let ready = Arc::new((
        Mutex::new(RemoteDragReady {
            requested: false,
            result: None,
        }),
        Condvar::new(),
    ));
    REMOTE_DRAGS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id.clone(), ready.clone());
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let cancel_id = id.clone();
    std::thread::spawn(move || unsafe {
        let mut ole_ready = false;
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if let Err(error) = OleInitialize(None) {
                callback(super::RemoteFileDragEvent::Cancelled(format!(
                    "OLE initialization failed: {error}"
                )));
                return;
            }
            ole_ready = true;
            // DoDragDrop 的模态循环从"本线程"的消息队列取鼠标事件。SendInput 注入的
            // 移动/松开默认投递到前台窗口线程，本线程收不到 → 拖拽不跟手、松手不落。
            // 创建属于本线程的隐形捕获窗口并 SetCapture，把注入事件路由进本线程队列
            // （等价于真实拖拽时源窗口 capture 鼠标的状态），且合成 LEFT_DOWN 也不会
            // 误点到光标下的前台应用。
            let previous_foreground =
                windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow();
            let capture_hwnd = create_drag_capture_window();
            // 守卫先建：后面任何一条 return/panic 都会走到 Drop，把捕获还回去。
            let _capture_guard = DragCaptureGuard(
                if capture_hwnd.0.is_null() {
                    None
                } else {
                    Some(capture_hwnd)
                },
                previous_foreground,
            );
            if capture_hwnd.0.is_null() {
                log::error!("[DRAG] 无法创建拖拽捕获窗口");
                return;
            }
            let input = [INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dwFlags: MOUSEEVENTF_LEFTDOWN,
                        ..Default::default()
                    },
                },
            }];
            SendInput(&input, size_of::<INPUT>() as i32);
            // Consume the initiating down on this STA. It activates our source and
            // updates this thread's GetKeyState snapshot before OLE inspects it.
            use windows::Win32::UI::WindowsAndMessaging::{PeekMessageW, PM_REMOVE};
            let deadline = Instant::now() + Duration::from_secs(1);
            let mut down_received = false;
            while Instant::now() < deadline && !down_received {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    down_received |= msg.message == WM_LBUTTONDOWN;
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                if !down_received {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            if !down_received {
                log::error!("[DRAG] native source did not receive initiating mouse down");
                return;
            }
            let _ = SetCapture(capture_hwnd);
            let data: IDataObject = RemoteDragDataObject {
                id: id.clone(),
                ready: ready.clone(),
                callback: callback.clone(),
            }
            .into();
            // 拖影：按第一个根条目的扩展名取系统类型图标（目标机无实体文件，仅视觉）。
            attach_drag_image(&data, roots.first().map(|r| r.name.as_str()));
            let source: IDropSource = RemoteDropSource {
                started: Mutex::new(Some(started_tx)),
                ready,
            }
            .into();
            let mut effect = DROPEFFECT_NONE;
            let result = DoDragDrop(&data, &source, DROPEFFECT_COPY, &mut effect);
            if result != DRAGDROP_S_DROP {
                callback(super::RemoteFileDragEvent::Cancelled(id.clone()));
            }
        }));
        if outcome.is_err() {
            log::error!("[DRAG] 合成拖拽线程 panic，已释放鼠标捕获并结束本次拖拽");
            callback(super::RemoteFileDragEvent::Cancelled(id.clone()));
        }
        REMOTE_DRAGS
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        if ole_ready {
            OleUninitialize();
        }
    });
    if let Err(error) = started_rx.recv_timeout(Duration::from_secs(2)) {
        cancel_remote_file_drag(&cancel_id);
        return Err(anyhow!("native drag did not start: {error}"));
    }
    Ok(())
}

pub fn complete_remote_file_drag(id: &str, paths: &[String], error: Option<String>) {
    let ready = REMOTE_DRAGS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(id)
        .cloned();
    if let Some(ready) = ready {
        let (lock, cv) = &*ready;
        lock.lock().unwrap_or_else(|e| e.into_inner()).result =
            Some(error.map_or_else(|| Ok(paths.to_vec()), Err));
        cv.notify_all();
    }
}

pub fn cancel_remote_file_drag(id: &str) {
    if !REMOTE_DRAGS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains_key(id)
    {
        return;
    }
    complete_remote_file_drag(id, &[], Some("drag cancelled".into()));
    let input = [INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dwFlags: MOUSEEVENTF_LEFTUP,
                ..Default::default()
            },
        },
    }];
    unsafe {
        SendInput(&input, size_of::<INPUT>() as i32);
    }
}

/// 启动剪贴板监听：创建隐藏消息窗口 + AddClipboardFormatListener，
/// 收到 WM_CLIPBOARDUPDATE 时读剪贴板并回调（按精确 sequence 跳过本机写入）。
pub fn start_clipboard_watcher(
    cb: Box<dyn Fn(ClipboardContent) + Send + 'static>,
) -> ClipboardWatcherHandle {
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<u32>();

    std::thread::spawn(move || {
        unsafe {
            let class = w!("RuissClipboardListener");
            let hinst: HINSTANCE = GetModuleHandleW(None).ok().unwrap().into();
            let wc = WNDCLASSW {
                style: WNDCLASS_STYLES(0),
                lpfnWndProc: Some(clip_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinst,
                hIcon: HICON::default(),
                hCursor: HCURSOR::default(),
                hbrBackground: HBRUSH::default(),
                lpszMenuName: PCWSTR::null(),
                lpszClassName: class,
            };
            // 记录线程 id，stop 时用 PostThreadMessageW 唤醒 GetMessageW。
            // 暂停→立即恢复会紧接着重启监听：上一轮线程退出时要 UnregisterClassW，
            // 注销若恰好落在本轮 RegisterClassW 与 CreateWindowExW 之间，首次建窗会失败。
            // 窗口类已存在时 RegisterClassW 返回 ERROR_CLASS_ALREADY_EXISTS（忽略即可），
            // 所以建窗失败就重试几次。
            let mut hwnd = None;
            for attempt in 0..20 {
                let _ = RegisterClassW(&wc);
                match CreateWindowExW(
                    WS_EX_NOACTIVATE,
                    class,
                    w!("ruiss-clip"),
                    WS_POPUP,
                    0,
                    0,
                    0,
                    0,
                    None,
                    None,
                    hinst,
                    None,
                ) {
                    Ok(h) => {
                        hwnd = Some(h);
                        break;
                    }
                    Err(_) if attempt < 19 => {
                        std::thread::sleep(std::time::Duration::from_millis(25));
                    }
                    Err(_) => {}
                }
            }
            let Some(hwnd) = hwnd else {
                let _ = ready_tx.send(0);
                return;
            };
            let _ = AddClipboardFormatListener(hwnd);
            let _ = ready_tx.send(GetCurrentThreadId());

            CLIP_CB.with(|c| *c.borrow_mut() = Some(cb));

            let mut msg = MSG::default();
            // GetMessageW 收到 WM_QUIT 返回 false → 退出循环
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let _ = RemoveClipboardFormatListener(hwnd);
            let _ = DestroyWindow(hwnd);
            let _ = UnregisterClassW(class, hinst);
        }
    });

    let tid = ready_rx.recv().unwrap_or(0);
    if tid == 0 {
        log::warn!("[CLIPBOARD] 剪贴板监听窗口创建失败，本次监听未生效");
    }
    ClipboardWatcherHandle {
        stop: Some(Box::new(move || {
            if tid != 0 {
                unsafe {
                    let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
                }
            }
        })),
    }
}

thread_local! {
    static CLIP_CB: RefCell<Option<Box<dyn Fn(ClipboardContent) + Send>>> = const { RefCell::new(None) };
}

/// Read each physical clipboard change; retry transient locks without losing a copy.
unsafe extern "system" fn clip_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    use windows::Win32::UI::WindowsAndMessaging::{KillTimer, SetTimer, WM_TIMER};
    if msg == WM_CLIPBOARDUPDATE || (msg == WM_TIMER && wparam.0 == 1) {
        let _ = KillTimer(hwnd, 1);
        if should_ignore_clipboard_notification(GetClipboardSequenceNumber()) {
            return LRESULT(0);
        }
        match try_read_clipboard() {
            Some(content) => CLIP_CB.with(|c| {
                if let Some(cb) = c.borrow().as_ref() {
                    cb(content);
                }
            }),
            None => {
                SetTimer(hwnd, 1, 50, None);
            }
        }
        return LRESULT(0);
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_png_formats_convert_to_bgra_without_panicking() {
        let cases: &[(png::ColorType, &[u8], &[u8])] = &[
            (
                png::ColorType::Rgb,
                &[10, 20, 30, 40, 50, 60],
                &[60, 50, 40, 255, 30, 20, 10, 255],
            ),
            (
                png::ColorType::Rgba,
                &[10, 20, 30, 80, 40, 50, 60, 90],
                &[60, 50, 40, 90, 30, 20, 10, 80],
            ),
            (
                png::ColorType::Grayscale,
                &[10, 40],
                &[40, 40, 40, 255, 10, 10, 10, 255],
            ),
            (
                png::ColorType::GrayscaleAlpha,
                &[10, 80, 40, 90],
                &[40, 40, 40, 90, 10, 10, 10, 80],
            ),
        ];
        for (color, pixels, expected) in cases {
            let mut bytes = Vec::new();
            {
                let mut encoder = png::Encoder::new(&mut bytes, 1, 2);
                encoder.set_color(*color);
                encoder.set_depth(png::BitDepth::Eight);
                encoder
                    .write_header()
                    .unwrap()
                    .write_image_data(pixels)
                    .unwrap();
            }
            let dib = png_to_dib(&bytes).unwrap();
            assert_eq!(&dib[40..], *expected, "{color:?}");
            assert!(png_to_dib(&bytes[..bytes.len() / 2]).is_none());
        }
    }

    #[test]
    fn hglobal_reader_copies_exact_bytes_and_utf16_text() {
        unsafe {
            // 字节块：GlobalSize 与实际一致 → 原样读出
            let payload: [u8; 5] = [1, 2, 3, 4, 5];
            let h = GlobalAlloc(GMEM_MOVEABLE, payload.len()).unwrap();
            let p = GlobalLock(h);
            assert!(!p.is_null());
            std::ptr::copy_nonoverlapping(payload.as_ptr(), p as *mut u8, payload.len());
            let _ = GlobalUnlock(h);
            assert_eq!(
                read_hglobal_bytes(h.0 as *mut c_void).as_deref(),
                Some(&payload[..])
            );
            let _ = windows::Win32::Foundation::GlobalFree(h);

            // UTF-16 文本（含中文），遇 0 截断
            let text: Vec<u16> = "粘贴板 clipboard"
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let h = GlobalAlloc(GMEM_MOVEABLE, text.len() * 2).unwrap();
            let p = GlobalLock(h);
            assert!(!p.is_null());
            std::ptr::copy_nonoverlapping(text.as_ptr() as *const u8, p as *mut u8, text.len() * 2);
            let _ = GlobalUnlock(h);
            assert_eq!(
                read_global_string(h.0 as *mut c_void).as_deref(),
                Some("粘贴板 clipboard")
            );
            let _ = windows::Win32::Foundation::GlobalFree(h);
        }
    }

    #[test]
    fn copy_readable_block_refuses_unreadable_tail() {
        // 2026-12-26 崩溃：GlobalSize 声称 0x11FA5D，但块后半段不可读 → memcpy 读越界 0xc0000005。
        // 修复后同样条件下必须“安全失败”而不是崩。
        use windows::Win32::System::Memory::{
            VirtualAlloc, VirtualFree, MEM_COMMIT, MEM_DECOMMIT, MEM_RELEASE, MEM_RESERVE,
            PAGE_READWRITE,
        };
        unsafe {
            let p = VirtualAlloc(None, 4096, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
            assert!(!p.is_null());
            // 已提交可读 → 正常拷出
            assert_eq!(copy_readable_block(p, 4096).map(|v| v.len()), Some(4096));
            // 反提交（= 声称范围内有不可读页）→ 必须返回 None，不能崩
            assert!(VirtualFree(p, 4096, MEM_DECOMMIT).is_ok());
            assert!(copy_readable_block(p, 4096).is_none());
            let _ = VirtualFree(p, 0, MEM_RELEASE);
            // 空指针 / 0 / 超上限 → None
            assert!(copy_readable_block(std::ptr::null(), 16).is_none());
            assert!(copy_readable_block(p, 0).is_none());
            assert!(copy_readable_block(p, usize::MAX).is_none());
        }
    }

    #[test]
    fn raw_relative_mouse_preserves_signed_delta() {
        assert_eq!(raw_relative_delta(0, 7, -4), Some((7, -4)));
    }

    #[test]
    fn clipboard_notification_ignores_only_local_writes() {
        // 本机写入后的通知（序列号不超过记录的本地写入）→ 跳过
        assert!(clipboard_notification_is_local(120, 120));
        assert!(clipboard_notification_is_local(120, 125));
        // 外部程序复制必然产生更大的序列号 → 必须处理（不能误吞用户真实复制）
        assert!(!clipboard_notification_is_local(126, 125));
        // 没有记录过本地写入 → 一律处理
        assert!(!clipboard_notification_is_local(126, 0));
        // 序列号读取失败（0）→ 保守处理，不跳过
        assert!(!clipboard_notification_is_local(0, 125));
    }

    #[test]
    fn emergency_hotkey_requires_all_modifiers_and_keydown() {
        // 只用 Ctrl+Alt+Shift 之外的真实键状态无法在单测里伪造，
        // 这里验证"非 R 键 / 非按下"一律不触发，避免误触发强制归还。
        assert!(!is_emergency_release_hotkey(WM_KEYDOWN, 0x41)); // A
        assert!(!is_emergency_release_hotkey(WM_KEYUP, 0x52)); // R 抬起
    }

    #[test]
    fn raw_relative_mouse_drops_zero_and_absolute_packets() {
        assert_eq!(raw_relative_delta(0, 0, 0), None);
        assert_eq!(
            raw_relative_delta(MOUSE_MOVE_ABSOLUTE.0, 32_768, 32_768),
            None
        );
    }

    #[test]
    fn low_level_hook_side_specific_modifiers_are_normalized() {
        assert_eq!(vk_to_key(0xA0), Key::Shift);
        assert_eq!(vk_to_key(0xA1), Key::Shift);
        assert_eq!(vk_to_key(0xA2), Key::Ctrl);
        assert_eq!(vk_to_key(0xA3), Key::Ctrl);
        assert_eq!(vk_to_key(0xA4), Key::Alt);
        assert_eq!(vk_to_key(0xA5), Key::Alt);
    }

    #[test]
    fn injected_keyboard_is_captured_only_while_windows_controls_remote() {
        assert!(should_capture_keyboard_event(true, false, false, false));
        assert!(!should_capture_keyboard_event(true, true, false, false));
        assert!(should_capture_keyboard_event(true, true, true, false));
        assert!(!should_capture_keyboard_event(true, true, true, true));
        assert!(should_capture_keyboard_event(false, true, false, false));
    }

    #[test]
    fn xbuttons_map_to_back_and_forward_ids() {
        assert_eq!(xbutton_id_from_mouse_data(1 << 16), Some(3));
        assert_eq!(xbutton_id_from_mouse_data(2 << 16), Some(4));
        assert_eq!(xbutton_id_from_mouse_data(0), None);
    }

    #[test]
    fn edge_probe_advertises_copy_only_for_captured_files() {
        assert_eq!(edge_probe_effect(true), DROPEFFECT_COPY);
        assert_eq!(edge_probe_effect(false), DROPEFFECT_NONE);
    }
}

// ===== 开机自启（写/删 HKCU\...\CurrentVersion\Run 注册表 Run 键）=====

/// 设置开机自启。enabled=true 写入 Run 键（值名 Ruiss，指向当前 exe）；
/// false 删除该键。用系统自带 reg.exe，不新增依赖（w64devkit 工具链下
/// windows crate 注册表 API 需要额外 feature，风险高）。
pub fn set_autostart(enabled: bool) -> Result<(), String> {
    use std::process::Command;
    let run_key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
    let exe = std::env::current_exe().map_err(|e| format!("获取当前 exe 路径失败: {e}"))?;
    let exe_str = exe.to_string_lossy().into_owned();

    if enabled {
        // 值带引号包裹：路径含空格时 Windows 也能正确启动
        let value = format!("\"{exe_str}\"");
        let status = Command::new("reg")
            .args([
                "add", run_key, "/v", "Ruiss", "/t", "REG_SZ", "/d", &value, "/f",
            ])
            .status()
            .map_err(|e| format!("调用 reg.exe 失败: {e}"))?;
        if !status.success() {
            return Err(format!(
                "写入注册表开机自启失败（reg add 退出码 {:?}）",
                status.code()
            ));
        }
        log::info!("开机自启已启用: {exe_str}");
    } else {
        // 键不存在时 reg delete 返回非 0，属正常情况，忽略
        let _ = Command::new("reg")
            .args(["delete", run_key, "/v", "Ruiss", "/f"])
            .status();
        log::info!("开机自启已关闭");
    }
    Ok(())
}
