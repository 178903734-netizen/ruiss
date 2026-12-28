# CHANGELOG

## 2026-12-28 — 外部暂停/恢复剪贴板同步（本机控制端口 + 对端 ClipboardPause）

- 需求：Mac 群发脚本 wxx.py 推送期间要关掉 Ruiss 剪贴板同步，原来靠托盘菜单 +
  截图 OCR 点设置窗口（一次 13–15 秒）且只关 Mac 端；改为两端一起暂停/恢复。
- 新增本机 loopback 控制端口 `127.0.0.1:5210`（`src-tauri/src/control.rs`，只绑
  loopback；可用 `RUISS_CONTROL_PORT` 覆盖，避开 5200/5300 跨机通道）。一行 JSON 请求
  → 一行 JSON 响应：`{"cmd":"pause"}` / `{"cmd":"resume"}` / `{"cmd":"status"}` /
  `{"cmd":"clipboard_pause","on":true|false}`；响应带 `paused`、`clipboardEnabled`、
  `clipboardActive`、`connected`、`peerPaused`、`peerVersion`、`peerAck`、`version`。
- 协议新增 Ctrl 消息 `Payload::ClipboardPause { on, ack }`（`core/protocol.rs`）：
  发起端发 `ack=false`，对端应用后回 `ack=true`；发起端最多等 800ms 确认。
  旧版对端不认识该变体会反序列化失败断链 → 两端必须同版本（0.2.1）一起升级。
- 暂停语义（收发双向都停）：
  - 本机立即 Drop `ClipboardSync` 停剪贴板监听；暂停期间 relink 也不启动
    （`apply_link_config` 用 `clip_enabled && !clip_paused`）；
  - 路由层（`run_incoming_router`）丢弃对端来的
    `ClipboardText/Image/ImageStart/Chunk/End/Clear/Files`（`Payload::is_clipboard_sync`）；
  - 恢复按各自 `settings.clipboard_enabled` 回到暂停前状态（原本关的仍关），
    只启停剪贴板监听，不重启网络；暂停是运行期状态，不写 settings.json；
  - 重连后本机若仍暂停，收到对端第一个 Heartbeat 时重新通知对端。
- 版本 0.2.0 → 0.2.1（`Cargo.toml` / `tauri.conf.json` / `package.json` /
  `package-lock.json`，两端同版本才能互通）。
- Mac 群发脚本 `wxx.py`：`ruiss_clipboard_off()` / `ruiss_clipboard_restore()` 改为
  调控制端口（毫秒级），删除托盘菜单 + OCR 界面自动化整段；`finally` 恢复逻辑不变。
- 诊断/健壮性：
  - `clipboard::handle_remote` 收到对端文本/图片/清空并写入本机时补对称日志
    （与发送侧「本机复制文本/图片 → 发送对端」对应），便于暂停/恢复联调取证；
  - Windows `start_clipboard_watcher` 建监听窗口失败时重试（暂停→立即恢复时
    上一轮线程 `UnregisterClassW` 与新建窗竞态），建窗失败会 `log::warn`。

## 2026-12-26 — 修复 Windows `ruiss.exe` 随机崩溃（剪贴板 "PNG" 读取 memcpy 越界）

- 现象：Windows 上 Ruiss 用着用着无提示退出。Application 日志 `Application Error 0xc0000005`，
  模块 `msvcrt.dll` 偏移 `0x74580`（= `memcpy+0x1c0`），WER 故障桶 `1907396959360191282`；
  12-25 两次（10:18 / 21:23）、12-26 一次（11:26）完全同签名。
- 根因（用自建调试器附加到运行中的 ruiss 抓到调用栈 + minidump）：
  崩溃线程是 `start_clipboard_watcher` 的剪贴板监听窗口线程，
  `DispatchMessageW → clip_wnd_proc → read_inner → read_global_bytes`
  读剪贴板注册格式 “PNG” 时，`GlobalSize(hgl)` 返回 0x11FA5D，但该 HGLOBAL 从
  `ptr+0xDF010` 起已不可读；`from_raw_parts(ptr, GlobalSize)` 后 `to_vec()` 的
  `memcpy` 读越界 → 0xc0000005 杀进程。与 12-25 的光标兜底改动无关。
- 修复（`platform/win.rs`）：
  - 新增 `copy_readable_block`：按声称长度申请缓冲后，**分块 `ReadProcessMemory`**
    （读自己进程）实际拷字节；遇到不可读页只会失败 → 返回 None 并 `log::warn!`，
    读不满就丢弃整块，绝不把不可信长度交给 memcpy。单块上限 256 MiB。
  - `read_global_bytes` / `read_global_string` / `dib_to_png` 全部走
    `read_hglobal_bytes`（GlobalLock → GlobalSize → copy_readable_block → GlobalUnlock）；
    `read_global_string` 改成先按字节安全拷出再解 UTF-16，不再把不可信指针当 `&[u16]`。
  - 顺带修 `repair_invisible_cursors`：`LoadCursorFromFileW` 的光标句柄此前从不释放，
    每次像素兜底泄漏 1 个/光标 → 补 `DestroyCursor`。
- 回归测试：`hglobal_reader_copies_exact_bytes_and_utf16_text`（字节/中文 UTF-16 读回）、
  `copy_readable_block_refuses_unreadable_tail`（VirtualAlloc 提交→反提交，模拟
  “GlobalSize 声称范围内有不可读页”必须返回 None 不崩）。

## 2026-12-25 — 光标残留根因修复（Windows 逐项像素兜底 / macOS 启动兜底）

- Windows `show_cursor()` 在 `SPI_SETCURSORS` 之后增加逐项像素兜底：读每个系统光标
  位图的可见像素数，可见像素 ≤ 1（透明残留）就用 `%WINDIR%\cursors` 的系统光标文件
  `SetSystemCursor` 显式换回。根因是默认 Windows 方案的注册表 `IBeam` / `Crosshair`
  是空字符串，`SPI_SETCURSORS` 刷不回来——实测重启后箭头/忙碌/手型都好了，唯独输入框
  里的文本光标可见像素仍为 0。
- 兜底覆盖 `hide_cursor` 替换的 5 个光标 id（箭头/文本/忙碌/手型/后台忙）+ 十字；
  像素读不到（-1）时不动该光标，避免误伤用户自定义方案。
- `show_cursor()` 在进程启动时本来就会被无条件调用（`lib.rs` setup），所以强杀
  `ruiss.exe` 后重新启动也会走这套兜底，不再需要手动跑恢复脚本。
- macOS 对称补启动兜底：跨屏隐藏光标时在 `~/Library/Application Support/com.ruiss.app/.cursor-state`
  留标记（hide 成功写 `hidden`，show 成功写 `visible`）。启动时标记为 `hidden`
  （上次进程在隐藏状态被强杀）或标记不存在（旧版本升级上来）才补一次
  `CGDisplayShowCursor`；正常退出后的启动不动隐藏计数，避免把计数多减 1
  导致之后 `hide_cursor` 失效（跨屏时 Mac 上出现双光标）。

## 2026-10-29 — 跨屏死锁自愈（控制租约）

- 跨屏期间双向每秒发送一次控制租约心跳（`ControlKeepAlive`）。此前只有「握手 3 秒
  超时」和「TCP 断线」两条自救路径，而对端应用层卡死或 UDP 指针通道中断时 TCP
  心跳仍正常，双方会永久停在「本机输入被吞、光标被隐藏」，只能重启。
- 任一方向 3 秒收不到对端租约即自动归还本机控制（恢复光标、解除输入屏蔽）并通知
  对端释放；Source 侧在确实持续发送移动、而对端连续报告 2 秒未收到指针帧时，
  判定 UDP 通道停滞并同样归还。
- 兼容未升级的对端：只有在收到过对端租约心跳后才启用租约超时，避免只升级一台机器
  导致正常跨屏被误弹回。
- 每轮跨屏开始/归还/断线都会清空租约时间戳，防止上一轮的旧时间戳让新一轮刚进入
  就被判超时。

## 2026-09-29 — macOS 本地打包流程（固定签名，隐私授权不再重设）

- 新增 `npm run package:mac`：编译 + 用固定证书签名 + 打 dmg；`npm run install:mac`
  退出旧应用后替换 `/Applications/Ruiss.app`，系统隐私授权不用重新设置。
- 签名身份固定在 `src-tauri/tauri.macos.conf.json`（"MiniCode Local Signing"），
  bundle id 保持 `com.ruiss.app`。签名后的 designated requirement 绑定证书而不是
  cdhash，所以重新编译、替换安装后「辅助功能 / 输入监控」授权继续有效；
  未签名应用按二进制哈希记录授权，编译一次就失效。
- `scripts/mac-signing.mjs` 统一校验签名（`--verify`、bundle id、requirement 不含
  cdhash），打包与安装两处共用；签名不合要求时脚本直接失败，不会产出"看着成功
  实际要重设授权"的包。
- `scripts/toolchain.mjs` 补 macOS 路径：面板 / 非交互 shell 的 PATH 里没有 cargo
  和 node，构建前临时补入 `~/.cargo/bin`、`/usr/local/bin`、`/opt/homebrew/bin`。
- `minicode.tasks.json` 增加 macOS 平台的「打包 macOS 安装包 / 安装到 应用程序」按钮。
- 面板任务补 macOS PATH：从面板（GUI 启动）跑任务时 PATH 只有
  `/usr/bin:/bin:/usr/sbin:/sbin`，找不到 `npm`，按钮点了会报 `npm: command not found`；
  现在各任务在 `macos` 覆盖里追加 `/usr/local/bin`、`/opt/homebrew/bin`，
  `cargo` 仍由 `scripts/toolchain.mjs` 在子进程里临时补入。

## 2026-09-29 — 跨系统剪贴板及边缘拖拽修复

- 文件清单到达后立即后台下载，校验完成再写入真实 CF_HDROP / NSURL。
  不再依赖 Windows 有系统超时的 WM_RENDERFORMAT，也不将 Mac 拖拽承诺当作
  Finder 的普通粘贴数据。大文件需等待设置页显示传输完成后粘贴。
- 图片使用 256 KiB 二进制分块，支持至 256 MiB PNG，避免 JSON 字节数组膨胀及
  16 MiB 单帧断线。两端必须同时更新。
- Windows PNG 解码支持 RGB、RGBA、灰度、灰度透明通道、索引色展开及 16 位降采样，
  不再按四通道盲读导致越界；文件写剪贴板失败会在传输记录中报告并保留已收到的数据。
- 心跳使用独立 interval，持续发送文件时仍准时发送；Windows 剪贴板写入使用
  有效所有者窗口，读取遇临时占用后重试，监听器重启不再沿用旧线程 ID。
- DragStart 与 TakeControl、MouseUp 保持顺序，并等待原生拖拽完成启动；Windows
  源窗口在光标处接收初始按下、获得前台捕获，结束/失败时恢复鼠标状态。
- Mac 使用专用源窗口、每个根文件一个 promise、一次下载供多文件共用；兑现失败
  回传 NSError，回调保持到所有文件兑现完毕。源端取消 Finder 拖拽的 Esc 不再
  被跨屏输入屏蔽吞掉，离开边缘探针时清除旧文件路径。
- 移除没有识别到原生拖拽时自动粘贴旧剪贴板的兜底。
- 新增大图片双向 TCP 传输、持续流量心跳、拖拽顺序和多 promise 共用结果回归测试。
  修正旧仲裁测试的静止计时前提，不改变仲裁行为。
- 验证：Windows release 模式 59 项测试全部通过（含双向 20 MiB 图片经实际 TCP 传输）；
  前端语法检查及 Mac 平台模块交叉类型检查通过。完整 Mac 应用构建受本机缺少 Apple SDK
  限制，原生双机拖放仍需实机验收。

## 2026-08-19 — 修复「Mac 崩溃后 Win 光标消失」等三类问题（光标/输入自救 + 文件剪贴板 + 跨屏拖拽）

### 1. 光标消失 / 本机输入被吞后再也回不来（新增多层自救）
- 根因：Win 端只在"自己是 Source"时用 `SetSystemCursor` 把系统光标替换成透明图标
  （系统级修改，进程死亡也不还原）；恢复只能靠本进程调 `show_cursor()`。而跨屏握手
  一旦完成（`tx_pointer_ready=true`）就**没有任何存活看门狗**，只剩 TCP 读超时兜底；
  藏光标期间本机点击/键盘又被钩子吞掉、托盘也点不到 → 只能重启。
- 修复：
  - `lib.rs` tick 循环任务体加 `catch_unwind`：这条任务同时承担看门狗/断线复位/紧急
    解锁，任何 panic 都不能把它杀掉；panic 后立即 `force_release()` 恢复本机。
  - 抽出 `force_local_reset` / `force_release` / `clear_pointer_sessions`，断线、看门狗、
    紧急热键、tick panic 四条路径统一收敛（原来各写一遍，容易漏）。
  - 输入消费线程处理单个事件也包 `catch_unwind`（panic 不再让整条输入链路死掉）。
  - panic hook 补防重入，并额外解除本机输入屏蔽（原来只恢复光标）。
  - **新增紧急解锁热键**：Windows `Ctrl+Alt+Shift+R` / macOS `Control+Option+Shift+R`。
    由低层键盘钩子（Win）/事件 tap（Mac）在"吞事件之前"识别，是光标隐藏且键盘被吞时
    唯一不依赖鼠标的自救入口。
- 验证：`cargo check` 通过；新增单测 `clipboard_notification_ignores_only_local_writes`、
  `emergency_hotkey_requires_all_modifiers_and_keydown`（本机测试二进制因 DLL 入口点
  不匹配无法启动，未执行，见「未验证」）。

### 2. 跨屏复制文件/压缩包粘贴无效
- Win 侧（懒传 offer 生命周期）：
  - `render_clipboard_hdrop` 原来**先取走 offer 再校验格式**，任何一次非 CF_HDROP 的
    延迟渲染请求都会把 offer 吃掉且不挂回 → 改为先校验格式再取。
  - 渲染失败/超时原来直接 return，剪贴板里那条延迟 `CF_HDROP` 仍在 → 之后每次 Ctrl+V
    都触发渲染又拿不到数据（"粘贴没反应"且永不自愈）。现在主动清掉失效占位
    （`drop_stale_lazy_clipboard`，带剪贴板所有者校验，不误清别人的内容）。
  - `read_inner` 在"本机自己挂着懒传占位"时不再读 `CF_HDROP`：读它会触发
    WM_RENDERFORMAT 提前消费 offer，并让调用线程阻塞最长 180s（`lib.rs` 跨屏携带
    剪贴板那条路径正是从输入消费线程调它）。
  - 本机所有剪贴板写入统一清掉陈旧占位（`clear_pending_lazy_offer`）。
  - `WM_CLIPBOARDUPDATE` 去重从"有没有懒传占位"的近似判断改为**按剪贴板序列号精确
    判定**（`current <= 本机写入序列号` 才算自己的回声），修掉 8-17 修复带来的副作用：
    收到 offer 后本机第一次真实复制可能被吞掉。
  - 粘贴回调**先注册等待者再发 ClipboardFileRequest**（原来顺序反了，对端秒传完成时
    找不到等待者会退化成写剪贴板，而剪贴板正被请求方占用 → 文件丢失）。
- Mac 侧（崩溃 + 粘贴）：
  - **所有 NSPasteboard/AppKit 操作统一切主线程**（新增 `run_on_main_thread`）。原来
    只有 `start_remote_file_drag` 做了主线程派发，其余读/写都在后台线程（tokio 网络
    任务、剪贴板轮询线程）——Apple 明确要求 AppKit 只在主线程使用，与主线程 WebKit
    剪贴板监听并发访问就是随机 `EXC_BAD_ACCESS` 崩溃（Tauri 官方 issue #3205 同栈）。
  - 剪贴板 promise 的 delegate 显式强引用（`NSFilePromiseProvider.delegate` 是 weak），
    限量 256 个防无限增长。
  - Mac 拖拽目标取窗口逐级回退 keyWindow → mainWindow → orderedWindows → windows
    （设置窗口 `visible:false`，原来经常直接 `no AppKit window for remote drag`）。

### 3. 跨屏拖拽卡死会锁住本机鼠标
- `RemoteDragDataObject::wait_for_paths`（OLE 模态循环里被调用）原来**无超时死等**，
  而该线程持有 `SetCapture`：对端不给数据时捕获永不释放，本机所有鼠标点击都送不到
  任何窗口（"鼠标点不动/找不到"）。现在 300s 有界等待，超时返回错误让 OLE 结束拖拽。
- 新增 `DragCaptureGuard`（RAII）：`ReleaseCapture` + `DestroyWindow` 无论正常返回、
  提前失败还是线程 panic 都会执行；拖拽线程整体包 `catch_unwind`。
- Mac 侧对应等待同样改为 300s 有界。

## 2026-08-18 — 新增 dev 分支 + GitHub Actions 自动编译（Windows + Mac Intel）

- 背景：开源后每次测试需要 Windows 和 Mac 两边手动打包，代码通过 GitHub 同步但不确定准确性。
- 新增 `dev` 分支：日常开发在此分支，push 后自动编译，验证通过再合到 `master`。
- 新增 `.github/workflows/build.yml`：push 到 dev/master 自动触发两个 job：
  - Windows：`npx tauri build` → NSIS 安装包（artifact 名 `Ruiss-Windows-x64`）
  - Mac Intel：`npx tauri build -- --target x86_64-apple-darwin` → DMG（artifact 名 `Ruiss-Mac-x64`）
  - 产物在 GitHub Actions 页面 Artifacts 区下载，免费不限次数。
- PROJECT.md 新增「分支工作流与 CI」段落，记录完整开发流程。
- 注意：Mac 为 Intel（x86_64），非 Apple Silicon；推送 GitHub 需代理。

## 2026-08-18 — 修复应用随机崩溃（Mutex 中毒级联 panic）

- 现象：Windows 上无提示直接退出，Mac 上弹崩溃对话框。无固定触发时机，使用中随机发生。
- 根因（lib.rs setup 阶段）：`router.lock().unwrap()` 共 5 处——正常时无害，
  但当任意后台线程（剪贴板/文件传输/网络回调）在持有 router Mutex 期间 panic，
  Mutex 变为 poisoned 状态，后续所有 `unwrap()` 调用级联 panic → 进程崩溃。
  Windows 上 WebView2/Tauri 会静默吞掉 panic（无错误对话框），Mac 上 crash reporter 弹出提示。
  代码其他 ~30 处锁操作已用 `unwrap_or_else(|e| e.into_inner())` 安全恢复，唯独这 5 处遗漏。
- 来源：line 51/95 为 8/5 初始代码，line 60/83 为 8/10 文件接收器，
  line 77 为 8/12 文件接收器重构——均非最近改动直接引入，但近期剪贴板懒传、
  看门狗等改动增加了持锁路径和出错概率，放大了触发频率。
- 修复（lib.rs）：5 处 `router.lock().unwrap()` 全部改为
  `router.lock().unwrap_or_else(|e| e.into_inner())`，与代码其余部分一致。
- 验证：`cargo check` 编译中（依赖多需较长时间），改动为纯模式替换语法无误。

## 2026-08-17 — 修复跨屏剪贴板懒传文件夹/压缩包粘贴失效

- 现象：跨屏复制粘贴文字/图片正常，但文件夹、压缩包等文件类型粘贴无反应。
- 根因（platform/win.rs clip_wnd_proc）：`set_clipboard_file_promise` 中
  `EmptyClipboard()` + 多次 `SetClipboardData()` 产生多条 `WM_CLIPBOARDUPDATE`，
  但 `LOCAL_CLIPBOARD_SEQUENCE` 的 `compare_exchange` 去重只能吞掉一条。剩余通知
  走进 `clipboard_read()` → `GetClipboardData(CF_HDROP)` 触发 `WM_RENDERFORMAT`
  向自己的窗口发消息 → `render_clipboard_hdrop` 被提前执行 → `PENDING_LAZY_HDROP`
  被消费 → 文件在后台静默传输完毕。用户真正粘贴时 offer 已空，粘贴无内容。
  文字/图片走内联传输（payload 直接携带数据），不经延迟渲染，不受影响。
- 修复（win.rs clip_wnd_proc WM_CLIPBOARDUPDATE 分支）：CAS 去重失败后，
  检测 `PENDING_LAZY_HDROP` 是否存在——若有，说明当前通知来自本机
  `set_clipboard_file_promise` 的写入，跳过本次读取，避免提前触发渲染。
- 验证：cargo check 通过。

## 2026-08-17 — README 增加交流群二维码与微信号

- 新增 docs/IMG_6373.jpeg（桌面 IMG_6373.jpeg 复制入库）。
- README.md 末尾新增「交流群」段落：欢迎扫码添加微信（微信号：hu1562）进群交流。
- 原因：开源项目（2026-08-14 推送 GitHub）需要给访客一个入群交流入口。

## 2026-08-16 — 跨屏握手看门狗：TakeControl 3 秒未确认自动回滚

修复：跨屏发起后对端若崩溃/卡死/双方抢控而未回 ControlReady，本机光标永久隐藏、
输入永久屏蔽（只能重启）的问题。现在 3 秒内未收到对端确认会自动恢复本机光标与
输入，并通知对端释放控制（含清理本机拖拽会话）。改动集中在 lib.rs：RouterState
新增 tx_take_at 计时字段；tick 循环（25ms）检查超时并回滚；所有 tx 状态复位点
（断线/Release/重配/接管）同步清空计时。验证：cargo check 通过。

## 2026-08-16 — 新增三平台视频文案（B站 / 抖音 / YouTube）

- 新增 docs/video-scripts.md：为开源发布准备的宣传视频脚本——
  通用演示镜头清单（11 个镜头）、B站中长视频口播稿+分镜（约 3'40"，
  含标题/封面/简介/时间轴/标签）、抖音竖屏口播稿+大字幕分镜（20s +
  10s 极简版）、YouTube 英文脚本（约 6 分钟，含标题/Description 章节/
  Tags）、发布建议与诚实边界（只宣传当前版本真实可用功能，Mac 端
  未实测前不出现 Mac 镜头）。
- 原因：项目已开源（2026-08-14 推送 GitHub），需要发 B站/抖音/YouTube
  宣传文案。

## 2026-08-15 — 修复开机自启不生效（mac/win 都只存了设置、从未真正注册系统）
根因：Settings 有 autostart 字段并持久化，但全项目没有任何代码调用操作系统注册自启
（无 tauri-plugin-autostart 依赖、无注册表 Run 键写入、无 LaunchAgent）。
修复：platform 层新增 set_autostart ——
- Windows：写/删 HKCU\Software\Microsoft\Windows\CurrentVersion\Run 键（值名 Ruiss，
  指向当前 exe，值带引号防空格路径被拆开；用系统自带 reg.exe，不新增依赖）
- macOS：写/删 ~/Library/LaunchAgents/com.ruiss.app.plist（RunAtLoad）
- save_settings 检测 autostart 变化时应用（失败不落盘）；启动时对齐一次（防升级/移机后失效）
- 已重新打包：D:/ruiss-target/release/bundle/nsis/Ruiss_0.2.0_x64-setup.exe（2026-08-15 22:46，含本修复）

## 2026-08-14 — 开源准备：README + MIT LICENSE + 仓库清理（已推送 GitHub）

- 新增 README.md：项目介绍、功能特性、技术栈、构建方式、使用说明、目录结构
- 新增 LICENSE：MIT 协议
- package.json 移除 `private: true`，正式开源
- .gitignore 排除本地 AI 工具数据（.workbuddy/.zcode/.claude/.codex-login/.cargo），并从 git 跟踪移除
- 远程仓库清理：删除 19 个 backup 备份分支，仅保留 master
- master 已推送至 https://github.com/178903734-netizen/ruiss（经 127.0.0.1:7890 代理）

## 2026-08-14 — 修复安装包缺 WebView2Loader.dll（安装后报"找不到 DLL"）

- **现象**：用户实测安装后运行报错「由于找不到 WebView2Loader.dll，无法继续执行代码」。
- **根因**：w64devkit GNU 工具链编译的 exe 动态依赖 WebView2Loader.dll（静态链接不可用），
  而打包器未把它自动打进 NSIS 安装包（build3.log 中 makensis 无任何 .dll 的 File 行）。
- **修复**：`src-tauri/tauri.conf.json` bundle 段新增 `resources`，把
  `target/release/WebView2Loader.dll` 显式映射进安装包根目录；同时 `targets` 从 `all` 改为
  `nsis`（跳过 MSI/wix 下载，避免再次卡网络）。
- 验证状态：待新打包完成（build4.log）后确认 makensis 日志含 WebView2Loader.dll 的 File 行。

## 2026-08-14 — 接入 Tauri 打包工具链，支持打 Windows 安装 exe

- 新增根目录 package.json（private），本地安装 @tauri-apps/cli 2.11.4（未用全局，避免改系统环境）。
- 打包命令：`npx tauri build` → 产出 `src-tauri/target/release/bundle/nsis/Ruiss_<ver>_x64-setup.exe`
  （NSIS 安装程序）+ MSI + 免安装 exe；安装程序会把 GNU 运行时 DLL（libgcc_s_seh-1.dll /
  libstdc++-6.dll / libwinpthread-1.dll）一并装进 Program Files，用户装完即用，无需手动带 DLL。
- 注意：图标暂沿用 `src-tauri/icons/icon.ico`（仅 641B 占位图），正式上线前应替换多尺寸正式图标。

## 2026-08-13 — 修复打包产物输出位置：固定到 D:/ruiss-target

- **现象**：每次 `cargo build` 产物都跑到 `src-tauri/target`，而不是预期的 `D:/ruiss-target/debug`。
- **根因**：`scripts/set-ruiss-env.ps1` 虽写了 `CARGO_TARGET_DIR=D:\ruiss-target`，但该脚本未成功执行过
  （用户级环境变量为空），cargo 找不到该变量便退回默认目录 `src-tauri/target`。
- **修复**：打包命令显式指定 `env CARGO_TARGET_DIR=D:/ruiss-target cargo build`，不再依赖环境变量。
  已在 PROJECT.md「常用命令 → 打包」段落固化该用法。
- 验证：`env CARGO_TARGET_DIR=D:/ruiss-target cargo build` 成功，产物 `D:/ruiss-target/debug/ruiss.exe`
  （21:37 生成）；`src-tauri/target/debug/ruiss.exe` 不存在（确认未跑错位置）。

## 2026-08-13 — 远程拖拽带系统图标拖影 + 拖拽启动时序优化（Windows）；同步 mac 编译修复

- **拖拽图标拖影（win.rs，新增 attach_drag_image）**：用
  IDragSourceHelper::InitializeFromBitmap 给合成拖拽挂文件类型图标拖影——目标机
  没有实体文件，用 SHGetFileInfoW + SHGFI_USEFILEATTRIBUTES 按扩展名从注册表
  解析类型图标，DrawIconEx 画 32x32 位图，COLOR_WINDOW(5) 作透明 key 色；
  失败只降级为系统默认光标，不影响拖拽本体。Cargo.toml 启用
  Win32_Storage_FileSystem 特性。
- **拖拽捕获窗口（win.rs，新增 create_drag_capture_window + SetCapture）**：
  DoDragDrop 的模态循环从"本线程"消息队列取鼠标事件，而 SendInput 注入的
  移动/松开默认投递到前台窗口线程 → 拖拽不跟手、松手不落。创建属于拖拽线程
  的隐形捕获窗口并 SetCapture，把注入事件路由进本线程队列（等价真实拖拽时源
  窗口 capture 鼠标），合成 LEFT_DOWN 也不会误点光标下的前台应用。
- **修复编译错误（win.rs）**：`SetCapture(Some(capture_hwnd))` →
  `SetCapture(capture_hwnd)`（Option<HWND> 不满足 Param<HWND, CopyType>）。
- **拖拽启动时序（file_transfer/mod.rs）**：DragStart 不再等完整目录树遍历——
  改为同步 build_roots 只 stat 顶层条目，立即把 DragStart 通告给对端，让对端
  在光标进入瞬间就启动合成拖拽；完整发送计划（build_plan）推迟到对端真正
  Drop（DragCommit → commit_drag）再构建，避免大文件夹遍历让对端拖拽起步过晚、
  用户松手时落点错乱。build_roots 与 build_plan 用相同顺序的 unique_logical_name，
  保证 DragStart 里的 root 名与后续 FileBatchStart 完全一致。
- **mac.rs**：PENDING_DRAG_PATHS 有效期 2s→15s，drag_probe_updated 持续刷新
  记录时间戳——用户在边缘犹豫/来回微移时路径不因有效期过期（跨屏触发那一刻
  才采样）。
- **同步远程 87686a2（修复 macOS 编译失败）**：移除 .cargo/config.toml 里的
  Windows 专用 target-dir（改由环境变量 CARGO_TARGET_DIR 控制，见
  scripts/set-ruiss-env.ps1）；修复 mac.rs RcBlock 非 Send、CGPoint Encode
  缺失、NSPoint FFI 桥接。
- 验证：Windows cargo check + build 通过（D:/ruiss-target/debug/ruiss.exe
  09:42 生成）；mac.rs 改动需 Mac 端编译确认。

## 2026-08-12 — 修复跨屏拖拽消息被分流丢弃（拖文件过去对端无文件）

现象：跨屏拖拽文件，对端完全没有文件。链路在"对端启动原生拖拽会话"处断开。

- **根因**：net/mod.rs 的读循环按 payload 类型分流——FileBatch*/File* 系列进
  file_incoming（由 run_file_router 处理），其余进普通 incoming（run_incoming_router）。
  但 DragStart / DragCommit / DragCancel 三类跨屏拖拽会话消息漏加了 is_file 名单，
  落入普通队列后被 run_incoming_router 的 _ 分支直接丢弃：
  对端永远收不到 DragStart → 不启动 DoDragDrop/NSDraggingSession → 松开鼠标无 Drop；
  源端也收不到 DragCommit → 永远不 commit_drag → 文件永不发送。
- **修复（net/mod.rs，两端通用，无需分平台）**：把 DragStart / DragCommit / DragCancel
  加入 is_file 匹配列表，让它们进 file_incoming 由 run_file_router 处理。

## 2026-08-11（追加）— 修复 mac→win 跨屏"发起即归还"（Sink 自动返回误触发）

现象：mac→win 刚发起跨屏 ~1s 就被归还（win→mac 正常）。日志：发起 TakeControl 后
紧接着"对端归还控制"。

- **根因**：Win 收到 TakeControl 变成 Sink 后，注入光标落在入口边——而入口边恰好就是
  Win 自己的出口边（Mac 在 Win 右侧，入口 x=w-1 = 出口右边缘）。Win 端 Sink 自动返回
  （on_sink_tick）的判定是"注入光标停在出口边 150ms 没动就归还"→ 跨屏刚建立，Mac 侧
  手还停在边缘（触控板跨屏本就要求边缘停 150ms 触发），如果接下来 150ms 内没重新动起来，
  Win 立刻归还。之前没暴露是因为测双滚时手一直在滑（光标在动，计时持续重置）。
- **修复（arbiter.rs，两端都要重编）**：on_sink_tick 增加 sink_was_away 判定——只有
  【离开过出口边之后】再停回出口边 150ms 才算想返回；刚被接管时注入光标本来就在出口边，
  不算。on_peer_take 重置该标志。
- 附带：mac.rs 跨屏吞移动转发时加 debug 日志 [MAC-MOVE]（RUST_LOG=ruiss_lib=debug 可见，
  用于确认跨屏后移动事件是否持续转发到对端）。
- 验证：Windows cargo check 通过；测试代码编译通过（本机 0xc0000139 无法运行测试，
  断言已人工核对）；需双机重编后实机验证。

## 2026-08-11 — 根治 Mac 跨屏双滚 + Dock 隔空触发（Session tap + 吞移动 + 热区回避）

背景：此前 4e4ffc5（8/8）与 55e86cc（8/10）两次修复都被回退，两个老问题仍在
（Mac 跨屏到 Win 后滑触控板两边都滚 / Win 光标到任务栏时 Mac 隐藏光标出现在
Dock 位置并触发应用悬停动画）。本次基于 6618b71 实测结论重做。

- **为什么之前修不好（关键）**：
  - 4e4ffc5：warp 到屏幕中心切断坐标镜像（对端光标首动跳屏中央，"好像改了东西"）；
    吞移动无 delta 累积 → 对端光标卡住；释放时不恢复光标。
  - 55e86cc：补了虚拟位置/热区回避/释放恢复，方向正确，但 tap 仍在 HID 层——
    8/11 实验 6618b71 实测：触控板惯性滚动（momentum）由 WindowServer 内部合成
    派发，**HID 层 tap return None 拦不住**（Mac 应用照样滚），双滚根因没动到，
    所以 23 分钟后被回退。
- **问题 1 根因（双滚）**：momentum 由 WindowServer 合成、pid 非 0 → 旧的
  `pid != 0` 防回环早退把它当"自有注入"直通 → 跨屏期间 Mac 本地照滚。
  - tap 捕获层 HID → **Session**（WindowServer 对外派发层，momentum 派发给应用前
    必经此层，实测可拦）；
  - 早退 `pid != 0` → `pid == 本进程 pid`（OWN_PID OnceLock；Synergy/InputLeap
    同款：Session tap + 按 source pid 识别自身注入）→ momentum 落回正常"吞+转发"。
- **问题 2 根因（Dock 隔空触发）**：Source 跨屏期间本机 MouseMoved 只转发不吞 →
  隐藏光标与物理鼠标 1:1 滑向底部 Dock/顶部菜单栏热区 → macOS 在系统 UI 区域不
  约束 CGDisplayHideCursor（强制重显）+ 悬停动画只看位置必触发。
  - Source 跨屏（BLOCK_LOCAL_INPUT）期间吞 MouseMoved/Dragged，转发改用
    SOURCE_VIRTUAL_POS（delta 累积，与 Sink 侧 LOCAL_VIRTUAL_POS 同款机制）——
    光标冻结在安全位，本地零 hover，对端镜像不断；
  - 新增 warp_cursor_cross：落点 y 避开 Dock(20)/菜单栏(25) 热区 + 播种虚拟位置
    （x 仍在对侧边缘，不改屏幕中心——规避 4e4ffc5 的镜像断裂）；
  - 释放（blocked true→false）时把冻结光标 warp 回最后虚拟位置（补缺失的恢复）；
  - 仲裁器 Warp 排 TakeControl 前（warp 先于 blocked=true，种子确定），两个测试
    断言同步更新；win.rs 加同名桩（Windows 无热区问题，行为等同 warp_cursor）。
- 验证：Windows cargo check 通过（mac.rs 不参与 Windows 编译）；cargo test 本机
  已知 0xc0000139 不可用，仲裁器测试已人工核对断言。
- **需 Mac 实机验证**：①跨屏甩触控板，应只有对端滚（看日志 [MAC-SCROLL-DIAG]
  pid / blocked / sink，预期惯性段 pid≠本进程、被吞）；②Win 光标到任务栏，Mac
  无光标出现、无 hover 动画；③返回后光标落在手所在处；④win→mac（Mac 为 Sink）
  注入仍正常（验证 Session tap 下自有注入 pid 识别正确，无回环/无吞注入）。


## 2026-08-10 — 修复 M3 剪贴板/文件功能 Windows 编译错误（15 处）+ 清理 warning

- 背景：M3 跨屏剪贴板（文字/图片/文件）+ 文件传输 + 跨屏拖拽功能代码未提交且 Windows 侧编译失败（15 个 error，全部在 win.rs 新增剪贴板实现段）。
- 根因（windows crate 0.58 API 签名误用）：
  - GlobalLock 返回裸指针 `*mut c_void`（不是 Result）→ `.ok()?` 和 `if let Ok(ptr)` 全部编译失败，
    改为判空：`let ptr = GlobalLock(h); if ptr.is_null() { return None; }`（read_global_bytes /
    read_global_string / dib_to_png / 三处 clipboard_write_* 共 7 处）。
  - DragQueryFileW 只收 3 参数（windows crate 用 `Option<&mut [u16]>` 自带长度，不再传 cch）
    → 删掉第 4 参（read_hdrop 三处）。
  - RegisterClipboardFormatW 返回 u32（不是 Result）→ `if let Ok(fmt)` 改为 `if fmt != 0`
    （read_inner / clipboard_write_image 两处）。
  - HGLOBAL 在 Win32::Foundation 模块而非 System::Memory → 修正路径 + 顶部 import 补 HGLOBAL。
- 清理新增 warning：lib.rs 未使用的 Emitter import、win.rs 未使用的 wstr_to_string 函数。
- 验证：`CARGO_TARGET_DIR=D:/ruiss-target cargo check` 通过（EXIT_CODE=0，5s 增量）。
- 备注：期间曾遇 os error 32（文件被占用）——是 ruiss.exe 应用运行中锁住了 build 产物，
  关掉应用后编译正常；与代码无关。

## 2026-08-10 — M3：跨屏剪贴板（文字/图片/文件）+ 文件传输 + 跨屏拖拽

- 目标：在已完成的 M0/M1/M2（键鼠跨屏）之上，解锁"跨屏复制粘贴文字/图片/文件"
  和"跨屏拖拽图片/文件"。原 PROJECT.md「明确不做：文件拖拽」本次解锁。
- 协议（core/protocol.rs）：保留并启用 ClipboardText / ClipboardImage；新增
  ClipboardFiles（路径列表）、文件分块流 FileStart/FileChunk/FileEnd/FileCancel（256KB/块）、
  DragOffer（拖拽跨屏通告）。网络单帧上限 1MB→16MB（net/tcp.rs MAX_FRAME）。
- 平台剪贴板层（platform/win.rs + mac.rs）：
  - 读：clipboard_read() 按 files>image>text 优先级返回（Win: CF_HDROP / CF_PNG+CF_DIB→PNG /
    CF_UNICODETEXT；Mac: NSPasteboard NSFilenames/PNG/TIFF→PNG/NSString）。
  - 写：clipboard_write_text / write_image / write_files（Win: CF_UNICODETEXT /
    CF_DIB+CF_PNG / CF_HDROP；Mac: NSPasteboard 对应类型）。
  - 监听：start_clipboard_watcher（Win 用 AddClipboardFormatListener + 隐藏窗口；
    Mac 用 NSPasteboard changeCount 轮询）。LOCAL_WRITE 标志防回环（本机写入触发的变化跳过）。
- 剪贴板同步（clipboard/mod.rs）：本机变化→发对端；对端 Clipboard* 消息→写本机剪贴板。
- 文件传输（file_transfer/mod.rs）：FileSender 分块发送（uuid 标识，下载目录 dirs::download_dir，
  重名自动加 (1)(2)）；FileReceiver 状态机写盘，完成后路径写入本机剪贴板 + emit
  "file-received" 通知前端。
- 跨屏拖拽（lib.rs execute_action）：TakeControl 时若左键按下，读本机剪贴板（文件/图片/文字）
  带过去；对端收到 DragOffer 后文字/图片在光标处注入粘贴（Mac: Cmd+V / Win: Ctrl+V），
  文件传完路径已入剪贴板供手动粘贴。
- 集成（lib.rs）：apply_link_config 按 clipboard_enabled 启动 ClipboardSync；注册
  send_file / pick_and_send_file 命令（tauri-plugin-dialog）；run_incoming_router 分发
  剪贴板/文件/拖拽消息。前端 gui：加"跨屏文件传输"区（选文件发送 + 传输记录）。
- 依赖：arboard(已有) + png / dirs / uuid / tauri-plugin-dialog。
- 验证：Windows cargo check 通过（需在 C: 盘 target 编，D: 盘 .cargo-build-lock 有
  safe-delete 拦截导致的拒绝访问，无法复用）。Mac 端 mac.rs 新增剪贴板/拖拽代码为首次
  编写，需 Mac 端编译实测（NSPasteboard API 签名若有误，按报错迭代）。
- 已知待 Mac 验证：clipboard_read/write 的 NSPasteboard 调用、拖拽检测用 NSEvent
  修饰键判定；Win 端可编译但双机行为需实机联测。

## 2026-08-08(5) — 回退 4e4ffc5（mac 跨屏双滚 + Dock 隔空触发），对齐 2b01364

- 原因：4e4ffc5 在 Mac 端实测有问题（用户反馈"好像改了东西"），回退到
  已验证的 2b01364（双击 click state + MouseDragged 拖动修复）。
- 方式：git revert --no-edit 4e4ffc5 生成反向提交 f20075d，保留完整历史、
  可正常推送；代码状态与 2b01364 完全一致（git diff 2b01364 HEAD 仅剩
  .workbuddy 记忆文档差异，mac.rs 已一致）。
- 验证：git diff 2b01364 HEAD --stat 无 mac.rs；cargo 不重新编译
  （mac.rs 不参与 Windows 编译）。

## 2026-08-08(4) — 修复 Mac 端双击失效：注入事件补 click state

- 现象：跨屏到 Mac 后双击（进文件夹/打开应用）失效，变成两次单击只选中不打开。
- 根因：mac.rs InputInjector 注入鼠标按下事件时未设置 kCGMouseEventClickState 字段，
  macOS 窗口服务把两次注入点击识别为两次独立单击而非一次双击（Finder 双击打开依赖该字段）。
  7775a7c 曾修过但连带 CGEventSource 跨线程问题被回退，本次只动注入 click state。
- 修复（src-tauri/src/platform/mac.rs，仅 InputInjector，不碰 CGEventSource）：
  - 新增 ClickState（last_time / last_pos / count）+ 常量 DOUBLE_CLICK_WINDOW=500ms、
    DOUBLE_CLICK_DISTANCE=4px。
  - InputInjector 增加 Mutex<ClickState> 字段（new() 初始化）。
  - inject() 的 MouseButton down 分支：距上次点击 ≤500ms 且落点偏移 ≤4px → count+1，
    否则重置为 1；通过 ev.set_integer_value_field(MOUSE_EVENT_CLICK_STATE, count)
    写入事件字段；up 分支不写（保持默认）。
- 验证：Windows 侧不编译 mac.rs（cfg gate），cargo check 仅确认项目整体未破坏；
  mac.rs 需 Mac 端编译实测（双击打开文件夹、滑动选中、单击拖拽）。

## 2026-08-08(3) — 键盘映射补齐：导航键 + 标点符号（只改映射表，不动注入器）

- 背景：7775a7c 曾补齐键盘映射但连带 CGEventSource 复用导致 Mac 编译报
  NonNull<CGEventSource> cannot be sent between threads（21 个错误），
  回退后又丢了键盘映射修复。本次只做映射表补齐，不碰 InputInjector，
  Mac 端无编译风险。
- keys.rs：Key 枚举新增导航/编辑键（Delete/Home/End/PageUp/PageDown/Insert/CapsLock）
  和标点符号（Comma/Period/Slash/Semicolon/Quote/LBracket/RBracket/Backslash/Minus/Equals/Backtick）。
- win.rs：VK_MAP 补齐对应 Windows VK 码（0x2E/0x24/0x23/0x21/0x22/0x2D/0x14、
  0xBC-0xC0 等），解决 Win 按键在捕获侧变成 Other、目标端乱码/丢键。
- mac.rs：CG_MAP 补齐对应 CGKeyCode（Delete→117、Home→115、End→119、PageUp→116、
  PageDown→121、Insert→114、CapsLock→57、标点→43/47/44/41/39/33/30/42/27/24/50）。
- 验证：Windows cargo check 通过（1.97s 零错误）；mac.rs 改动为纯数据表，
  Windows 不编译，需 Mac 端编译确认。

## 2026-08-08(2) — 回退到 8907359（Mac 端问题多，对齐已验证版本）

- 原因：7775a7c（双击/滑动选中 + 键盘映射修复）在 Mac 端实测问题太多，
  Mac 端暂时不可用 → 整体回退到 8907359（Sink 侧注入滚轮不吞）。
- 方式：git revert 生成反向提交（61a8512 回退 docs、92f0429 回退 fix），
  保留完整历史、可快进推送；代码状态与 8907359 完全一致（git diff 8907359 为空）。
- 原版本保留在本地备份分支 backup-5657fe5（含 7775a7c + 5657fe5），
  后续 Mac 端排查完可再 cherry-pick 回来。
- 验证：git diff 8907359 HEAD --stat 为空；已推送远程（5657fe5..92f0429）。

# 2026-08-07(3) — fix: Sink 侧注入滚轮不吞——对端滚动在本机生效
- 根因：win.rs mouse_proc 的 swallow 在 3d3e906（滚动双滚）加了 SINK_ACTIVE 后，
  mac→win 时 win 是 Sink，从对端转发注入的滚轮（LLMHF_INJECTED）被吞掉
  → win 应用收不到滚动，对端滚动在本机失效（mac 动、win 不动）。
- 修复：swallow 排除 injected_wheel（LLMHF_INJECTED 的滚轮消息）——放行对端注入的滚动；
  罗技平滑滚动同样带 INJECTED 一并放行；Sink 时本机无人操作，无双滚副作用。
- 验证：cargo build 通过；双机实测 mac→win 滚动恢复、win 本机滚轮仍被吞（防双滚）。

## 2026-08-07(2) — Mac 双鼠标再根治：CGDisplayHideCursor 只对前台应用生效

- 现象：换上 CGDisplayHideCursor 后 mac→win 仍双鼠标（mac/win 光标都在动）。
- 排查：代码链路无问题（win 光标能动证明 TakeControl 已触发，hide_cursor
  必被调到）；幂等标志无失衡路径。真正根因是 Apple 官方文档明确：
  CGDisplayHideCursor/ShowCursor **只对前台应用生效**（"To use these
  functions, your application must be in the foreground"）。跨屏瞬间 mac 上
  前台是桌面/其他窗口，ruiss 在后台 → hide 静默无效；返回值被 `let _ =`
  吞掉，失败无任何痕迹。win→mac 完美是因为 SetSystemCursor 无前台限制，
  且该方向 mac 作 Sink 本就不藏光标。
- 修复（src-tauri/src/platform/mac.rs，照抄 Synergy/InputLeap 的
  OSXScreen::hideCursor）：
  - 新增 allow_background_cursor_control()：私有 CGS API
    CGSSetConnectionProperty(_CGSDefaultConnection(), _CGSDefaultConnection(),
    "SetsCursorInBackground", true)，允许后台进程控制光标；
    hide_cursor/show_cursor 调 CG 前各执行一次（幂等设置，无副作用）。
  - CGDisplayHideCursor/ShowCursor 后补 CGAssociateMouseAndMouseCursorPosition(1)
    （InputLeap 注释：修 "mouse randomly not hiding/showing" 玄学 bug）。
  - CG 调用返回值不再丢弃，err 打 info 日志（[MAC-CURSOR] 前缀），
    下次再失效能直接从日志看到错误码。
  - 私有符号由 CoreGraphics framework 导出；自用工具不上 App Store，无审核风险。
- 验证：Windows 侧不编译 mac.rs（cfg gate），语法已审；需 Mac 端编译实测。

## 2026-08-07 — Mac 双鼠标根治：光标隐藏改 CGDisplayHideCursor 系统级

- 现象：mac→win 跨屏后 mac 侧光标没消失，mac/win 两边都有鼠标且都在滑动；
  win 侧已完美（SetSystemCursor 内核级替换）。
- 根因：mac.rs 用 NSCursor hide 隐藏光标——这是 app 级 API，苹果文档明确
  "只在光标位于本应用窗口时生效"。跨屏时光标在桌面/别的 app 窗口上，hide
  直接失效；之前的"移动补藏 + 100ms tick 补藏"调的也是 NSCursor hide，app 级
  补藏治不了 app 级失效。Source 侧移动放行转发，光标没藏住 → 看见 mac 本机
  光标动 + win 注入光标动 = 两边都有鼠标都在滑。
- 修复（src-tauri/src/platform/mac.rs）：hide_cursor/show_cursor 从 NSCursor
  hide/unhide 换成 CGDisplayHideCursor/CGDisplayShowCursor（CoreGraphics 系统级，
  与 win 的 SetSystemCursor 对称）。系统级隐藏不挑窗口，鼠标移动不自动重显。
  - 幂等：新增 CURSOR_HIDDEN 标志，hide 仅 false→true 调一次、show 仅 true→false
    调一次，严格配对，避免 CG 内部计数叠加导致 show 不回来。
  - 删除 CURSOR_HIDE_COUNT 计数（幂等后不再需要）。
  - enforce_cursor_hidden 改空实现（CGDisplayHideCursor 移动不重显，无需补藏）；
    tap 回调里两处补藏调用（pid!=0 注入分支、真实移动分支）删除。
  - 删除未使用的 use objc::{sel, sel_impl}。
- 验证：Windows 侧不编译 mac.rs（cfg gate），语法已审；mac.rs 需 Mac 端编译确认。

## 2026-08-06 — Windows 光标隐藏升级：SetSystemCursor 系统级透明替换（协作改动）

- 背景：ShowCursor 计数方案实测仍双鼠标（tao/其他窗口可把计数拉回），
  协作智能体改用 SetSystemCursor 系统级替换，修复其编译错误 + 崩溃恢复 bug。
- win.rs（Windows）：
  - hide_cursor()：创建 1x1 全透明光标（AND 全 1 / XOR 全 0），SetSystemCursor
    替换 4 种系统光标（箭头/文本/手型/等待）——内核级替换，任何窗口
    LoadCursor/SetCursor 都拿到透明图，不再受 per-thread 计数影响。
  - show_cursor()：SPI_SETCURSORS 从注册表重载所有系统光标。
    改为无条件执行（不检查 CURSOR_SUPPRESS）——修复崩溃/强杀后重启时
    show_cursor 因标志为 false 直接 return、系统光标永久透明的 bug。
  - enforce_cursor_hidden() 保留空实现（SetSystemCursor 无需补藏）。
  - 修复编译错误：CopyCursor 未解析 → 改为每次新建光标传给 SetSystemCursor
    （它会销毁传入句柄）；TRANSPARENT_CURSOR 静态 OnceLock<HCURSOR> 不满足
    Send/Sync → 删除静态缓存；CreateCursor 掩码指针类型 → *const c_void；
    SetSystemCursor 第二参数 → SYSTEM_CURSOR_ID(id)。
- mac.rs：enforce_cursor_hidden 的 NSCursor hide 改用
  performSelectorOnMainThread 调度主线程（NSCursor 必须在主线程调用）。
- 验证：Windows cargo check/build 通过（10:26 exe）；mac.rs 需 Mac 端编译确认。

## 2026-08-06 — 双鼠标根治：两端对称的"持续补藏"机制

- 根因：光标隐藏是"一次性"的，会被外部/系统拉回显示：
  - Windows：tao/WebView2 会不定期 ShowCursor(TRUE) 把计数拉回 0，原补藏只
    在鼠标移动事件时触发（mouse_proc），用户停手不动时补藏停止 → 光标重新出现。
  - macOS：NSCursor.hide 后系统在鼠标/触控板移动时自动重显光标，且 mac.rs
    完全没有补藏逻辑 → 一滑动双鼠标必现。
- 修复（两端对称三件事）：
  - lib.rs spawn_tick_task：Source 跨屏期间（linked）每 100ms 主动调
    platform::enforce_cursor_hidden()——停手不动也持续压制，不依赖移动事件。
  - mac.rs：新增 enforce_cursor_hidden()（CURSOR_SUPPRESS 时再 hide 一次），
    tap 回调里真实 MouseMoved 事件后调用（对抗 macOS 移动自动重显）；
    hide/show 改为计数配对（CURSOR_HIDE_COUNT 记录 hide 次数，show 循环 unhide
    同样次数，NSCursor 计数制防失衡）；CURSOR_HIDDEN 幂等标志废除（它会让
    补藏失效：外部拉回显示后标志仍是 true，hide_cursor 直接跳过）。
  - win.rs：enforce_cursor_hidden_on_move 改名为 pub enforce_cursor_hidden，
    供 lib.rs tick 调用（原有 mouse_proc 移动补藏保留）。
- 验证：cargo check 通过；mac.rs 改动需 Mac 端编译确认。

## 2026-08-06 — 修复返回光标位置 + 被控端光标可见性

- 现象 1：原路返回后鼠标从屏幕另一头出现（跨屏时 Source 侧 Warp 到对侧，返回时没 warp 回来）。
  - arbiter.rs：新增 exit_pos 字段记录跨屏出口位置 + exit_edge()/exit_pos() 访问器。
  - lib.rs：收到 ReleaseControl 时，根据 exit_edge/exit_pos 把光标 warp 回出口边内侧。
- 现象 2：Windows→Mac 跨屏后 Mac"显示被控但找不到鼠标"，必须大面积滑动才出现。
  - 根因：lib.rs 收到 TakeControl 时调 hide_cursor()，把被控端唯一的系统光标藏了
    （Mac 上注入事件移动的就是系统光标本身，没有第二个光标可显示）。
  - 修复：Sink 侧收到 TakeControl 改为 show_cursor()（保持可见）；Source 侧照旧隐藏。
- mac.rs：hide_cursor/show_cursor 幂等化（CURSOR_HIDDEN 标志位，NSCursor 计数制
  防 hide 重复调用后 unhide 拉不回来）。
- 验证：cargo check 通过；mac.rs 改动需 Mac 端编译确认。

## 2026-08-06 — Sink 侧原路返回判定放宽（触控板友好）

- 根因：Mac→Windows 跨屏后无法原路返回。on_sink_tick 要求注入光标精确停在
  出口边 2px 内且位置完全不变 150ms——触控板是相对移动 + 停手后惯性微移，
  位置差 1px 就重置计时，150ms 永远凑不满 → 返回判定永不触发。
- 修复（src-tauri/src/core/arbiter.rs）：
  - 新增 RETURN_MARGIN = 30：Sink 侧返回判定用 30px 宽边缘带（原 EDGE_MARGIN=2 仅用于
    Source 侧跨屏触发，保持精确防误触）。
  - 新增 JITTER_TOLERANCE = 3：注入位置变化 ≤3px 视为"停住"，不重置停留计时，
    抵消触控板惯性/微移。
- 事故记录：Mac 端推送 git-push.sh（36af9a6）时带上了 Mac 本地旧版 arbiter.rs，
  覆盖删除了本修复 → 已 reset 对齐远程后重新应用，确认两处修改在位。
- 验证：cargo check 通过；打包 D:/ruiss-target/debug/ruiss.exe。
- 同步：推送 GitHub，Mac 端 pull 后重新编译同版本测试。

## 2026-08-05 — M1 自测模式 v2：延迟回声 + 统计 + 注入测试

- 修复回环看不到效果的问题：
  - 根因一：即时回声被 Windows 按键状态合并吞掉（物理键未松开时注入同键按下无效）→ 改为
    "延迟回声"：按下先入表，松开时注入完整"按下+松开"对（物理键已抬起，必可见）。
  - 根因二：回环注入鼠标移动造成"被拖拽"手感 → 移动只计数不注入。
  - 修饰键（Ctrl/Alt/Win）按住期间不出回声，避免 Ctrl+C 等组合键被双重触发。
- 新增可观测验证：
  - 设置窗口实时统计（捕获鼠标/键盘数、注入成功/失败数，300ms 轮询）。
  - "注入测试"按钮：向当前聚焦窗口注入 `ruiss 123`，独立验证注入链路。
- 新增开发工具 examples/input_probe.rs：注入探针（full/move/hook 三模式），
  配合 RUISS_NO_SUPPRESS=1 可自动化验证捕获链路。
- 自动化验证结果：注入生效（GetAsyncKeyState 校验通过）、跨进程事件被钩子捕获
  （探针注入 3 次移动 → Ruiss 日志 3 条捕获）、正常模式防回环生效（注入事件被过滤）。
- win.rs：inject() 返回 SendInput 注入条数；钩子捕获事件加 debug 日志；
  支持 RUISS_NO_SUPPRESS=1 关闭注入过滤（仅开发验证用）。

## 2026-08-05 — M1 自测模式：本机捕获→注入链路

- 启用 windows crate 0.58 依赖（Win32 钩子 / 输入 / 消息 / 线程）。
- platform/win.rs 完整实现：WH_MOUSE_LL + WH_KEYBOARD_LL 低层钩子捕获（专用钩子线程 + 消息循环 +
  消费线程回调），SendInput 注入（VK + 扫描码 + 扩展位回放，鼠标坐标按主屏归一化）。
- 防回环：利用钩子自带的 LLMHF_INJECTED / LLKHF_INJECTED 标记丢弃注入事件（M1 防死循环，M2 防再转发）。
- core/protocol.rs：Payload::Key 增加 scan / extended 字段（精确回放左右 Ctrl、方向键等同码键）。
- lib.rs：新增 set_self_test 命令 + SelfTest 状态；支持 RUISS_SELF_TEST=1 启动即开自测。
- GUI：设置窗口加"M1 自测"开关区（窗口加高到 520）。
- 修复：Cargo.toml 去掉 cdylib（GNU 工具链 ld 导出序号溢出，"export ordinal too large"）。

## 2026-08-05 — 初始化项目骨架（M0）

- 按规划搭建 Ruiss 双机键鼠共享项目：git init、目录结构、Cargo.toml（Tauri 2 + tokio + arboard，平台依赖注释待 M1 启用）。
- Tauri 配置：托盘图标 + 设置窗口（默认隐藏，托盘菜单唤起）。
- 模块占位：core（protocol/geometry/keys）、platform（win/mac）、net（tcp/udp）、clipboard。
- 前端：gui/index.html 设置窗口一屏表单（本机名、对端 IP、屏幕布局、剪贴板开关、开机自启）。
- 文档：PROJECT.md（规划存档 + 项目地图）、CHANGELOG.md。
- 图标生成脚本 scripts/gen-icon.mjs（node 生成 PNG）。
- 原因：把规划落地为可运行的骨架，先跑通"托盘图标弹出来"，再按 M1→M4 迭代。

## 2026-08-06 — 跨屏桌面零 hover 改用"全屏透明罩子窗口"方案（回退 Raw Input 后）

- 背景：B 路线（Raw Input 相对位移）在 Windows 实测失败——吞掉本机
  MouseMove 后系统钳制光标，Raw Input 增量也丢失（154a1c1 提交注释里
  作者警告过的坑），对端光标钉死在边缘 → 回退到 16b6a0c（移动放行 +
  绝对坐标转发）
- 新方案：跨屏期间创建全屏透明罩子窗口（WS_EX_LAYERED + alpha=1 置顶），
  鼠标消息打在罩子上、桌面收不到 → 桌面文件零 hover；低层钩子仍在罩子
  之前拿到事件，绝对坐标转发数据链完全不变
- 代价：跨屏期间本机 UI 本就不操作（点击转发对端），罩子挡住符合预期
- 文件：win.rs（create_shield_window + SHIELD_HWND + set_local_input_blocked
  联动开合）、Cargo.toml（加 Win32_Graphics_Gdi / Win32_System_LibraryLoader）

## 2026-08-06 — Mac 双鼠标修复：被控端（Sink）吞掉本机 MouseMove

- 现象：Mac 被 Windows 控制时偶现双鼠标/乱跳——本机触控板一动，
  本机光标被"抢走"，与对端注入的移动打架（Windows 端对称存在）
- 修复：新增 SINK_ACTIVE 标志，Sink 期间捕获侧吞掉本机 MouseMove
  （win.rs mouse_proc / mac.rs tap 回调），光标只跟对端注入走
- 状态同步：TakeControl 收到→true、ReleaseControl→false、断线复位→false
- 文件：mac.rs / win.rs / lib.rs
