//! 鸿蒙专属 FFI 边界。编辑器与全部演示文稿逻辑保持在安全 Rust 上游。
//!
//! 上游 `deckcraft` 0.21.0 的宿主缝改为 `SlideApp::new(ctx, Platform) -> Result<Self, AppError>`：
//! `Platform` 聚合 InstallSpec / Host / settings Location / FileIntake / AudioOut /
//! ControlChannel / Frame / at_exit；0.20.0 的 `Services` 五函数闭包（pick_open / read /
//! write / download / host_save）全部迁入 `craft::host::Files` trait，经 `Host::builder().files()`
//! 注入。适配层用 `OhosFiles` 实现该 trait：pick/save 同步阻塞桥接 ArkTS 系统 picker
//! （与旧版 file_picker 同一 Waker 模式，bridge::request 本身即阻塞），read/write 走 std::fs；
//! 保存落点为 picker 授权 URI（沙箱外）时 Rust 写不了，经 'hostwrite' 桥接 ArkTS fileIo 落盘。
//! 调用序对齐桌面宿主 `apps/deckcraft/src/main.rs`：`SlideApp::new` → 每帧
//! `raw_input_hook` → `logic`（内含 craft 运行时的关闭决策）→ `ui`。纯 egui 渲染。
#![allow(clippy::needless_lifetimes)]
mod appearance;
mod bridge;
mod display_color;
mod file_open;
mod form_factor;
mod i18n;
mod input;
mod locale;
mod render;

use serde::Deserialize;
use deckcraft_ui_egui::SlideApp;
#[cfg(target_env = "ohos")]
use craft::host::{AppInfo, FileError, Host, PickId, PickKind, PickRequest, Picked, WriteIntent};
#[cfg(target_env = "ohos")]
use std::collections::HashMap;
#[cfg(target_env = "ohos")]
use std::path::{Path, PathBuf};
use std::{
    sync::{
        OnceLock,
        mpsc,
        atomic::{AtomicI8, Ordering},
    },
    time::{Duration, Instant},
};
use std::sync::Arc;
use std::sync::Mutex;

/// 把 `log` crate 的记录转到 hilog：wgpu-hal 的 EGL 诊断（平台选择 / surface 创建 / swap 失败）
/// 默认没有 logger 就会被丢掉，设备上完全看不见。
#[cfg(target_env = "ohos")]
mod glog {
    use std::ffi::{CString, c_char};

    unsafe extern "C" {
        fn dc_hilog(level: i32, message: *const c_char);
    }

    struct Hilog;

    impl log::Log for Hilog {
        fn enabled(&self, _: &log::Metadata<'_>) -> bool {
            true
        }

        fn log(&self, record: &log::Record<'_>) {
            let level = match record.level() {
                log::Level::Error => 2,
                log::Level::Warn => 1,
                _ => 0,
            };
            let line = format!("[{}] {}: {}", record.level(), record.target(), record.args());
            if let Ok(text) = CString::new(line) {
                // SAFETY: 有效的 NUL 结尾 C 字符串；dc_hilog 只读该指针。
                unsafe { dc_hilog(level, text.as_ptr()) };
            }
        }

        fn flush(&self) {}
    }

    static LOGGER: Hilog = Hilog;

    pub fn install() {
        if log::set_logger(&LOGGER).is_ok() {
            log::set_max_level(log::LevelFilter::Info);
        }
    }
}

#[derive(Deserialize)]
#[allow(dead_code)]
struct Config {
    files: String,
    #[serde(default)]
    documents: String,
    #[serde(default = "default_scale")]
    scale: f32,
    #[serde(default)]
    language: String,
    /// 系统 locale（`zh-Hans-CN` 这类 BCP-47 标签），决定「跟随系统」解析到哪种语言。
    #[serde(default, rename = "systemLocale")]
    system_locale: String,
    #[serde(default, rename = "displayP3")]
    display_p3: bool,
    #[serde(default, rename = "systemTheme")]
    system_theme: String,
    #[serde(default)]
    fullscreen: bool,
    #[serde(default, rename = "deviceType")]
    device_type: String,
    #[serde(default, rename = "widthVp")]
    width_vp: f32,
}
fn default_scale() -> f32 {
    1.
}

#[allow(dead_code)]
enum Message {
    Attach(usize, u32, u32),
    Resize(u32, u32),
    Detach,
    Frame,
    Active(bool),
    Input(input::Input),
    Open(String, Vec<u8>),
    Drop(String, Vec<u8>, f32, f32),
    DropFile(String, std::fs::File, f32, f32),
    Close,
    Wake(Duration),
    Command(String, serde_json::Value),
}

static SEND: OnceLock<mpsc::Sender<Message>> = OnceLock::new();
fn send(message: Message) {
    if let Some(tx) = SEND.get() {
        let _ = tx.send(message);
    }
}

/// 把 ArkTS 上报的系统主题透传给 appearance 模块。
static SYSTEM_THEME_TOKEN: AtomicI8 = AtomicI8::new(0);

/// # Safety
/// `ptr`/`len` 必须在调用期间指向可读内存；调用方保证。
unsafe fn bytes<'a>(ptr: *const u8, len: usize) -> Option<&'a [u8]> {
    if len > isize::MAX as usize || (ptr.is_null() && len != 0) {
        return None;
    }
    if len == 0 {
        return Some(&[]);
    }
    Some(unsafe { std::slice::from_raw_parts(ptr, len) })
}

fn copy_bytes(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(data.len())
        .map_err(|e| format!("Not enough memory to open file: {e}"))?;
    bytes.extend_from_slice(data);
    Ok(bytes)
}

fn write_temp_file(dir: &str, name: &str, bytes: &[u8]) -> std::io::Result<String> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let safe: String = name
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let path = std::path::Path::new(dir).join(format!("{stamp}_{safe}"));
    std::fs::write(&path, bytes)?;
    Ok(path.to_string_lossy().into_owned())
}

// ===================== FFI 导出（C++ 边界调用） =====================

/// # Safety
/// 指针/长度对必须指向可读内存直到本调用返回；notify 回调在进程生命周期内保持有效。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dc_init(ptr: *const u8, len: usize, notify: bridge::Notify) -> bool {
    let Some(data) = (unsafe { bytes(ptr, len) }) else {
        return false;
    };
    let Ok(config) = serde_json::from_slice::<Config>(data) else {
        return false;
    };
    if !config.scale.is_finite() || config.scale <= 0. || config.scale > 8. {
        return false;
    }
    bridge::init(notify);
    #[cfg(target_env = "ohos")]
    glog::install();
    // 上游 0.15.0 无 i18n 层：POSIX locale / HOME 供依赖 crate 读取；
    // 中文界面由宿主安装的 egui WidgetText 翻译钩子提供，按系统语言在启动时决定是否启用。
    locale::install(&config.files, &config.system_locale, &config.language);
    i18n::install();
    i18n::set_locale(&config.system_locale, &config.language);
    if !config.system_theme.is_empty() {
        let dark = config.system_theme.eq_ignore_ascii_case("dark");
        SYSTEM_THEME_TOKEN.store(if dark { 1 } else { -1 }, Ordering::Release);
        appearance::set_dark(dark);
    }
    let (tx, rx) = mpsc::channel();
    if SEND.set(tx).is_err() {
        return true;
    }
    std::thread::Builder::new()
        .name("deckcraft-native".into())
        .spawn(move || {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| worker(config, rx)))
                .is_err()
            {
                bridge::notify(0, "error", "Native host initialization failed", &[]);
            }
        })
        .is_ok()
}

/// # Safety
/// 指针/长度对必须可读直到返回。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dc_input(ptr: *const u8, len: usize) {
    let Some(data) = (unsafe { bytes(ptr, len) }) else { return; };
    let Ok(value) = serde_json::from_slice(data) else { return; };
    send(Message::Input(value));
}

/// # Safety
/// 同 `dc_init`。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dc_reply(
    id: u64,
    ok: bool,
    text: *const u8,
    text_len: usize,
    data: *const u8,
    len: usize,
) {
    let Some(text) = (unsafe { bytes(text, text_len) }) else {
        bridge::reply(id, Err("Invalid reply text buffer".into()));
        return;
    };
    let Some(data) = (unsafe { bytes(data, len) }) else {
        bridge::reply(id, Err("Invalid reply data buffer".into()));
        return;
    };
    let text = String::from_utf8_lossy(text).into_owned();
    bridge::reply(
        id,
        if ok {
            copy_bytes(data).map(|data| (text, data))
        } else {
            Err(text)
        },
    );
}

/// # Safety
/// 指针/长度对必须可读直到返回。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dc_open(text: *const u8, n: usize, data: *const u8, len: usize) {
    if let (Some(text), Some(data)) = (unsafe { bytes(text, n) }, unsafe { bytes(data, len) }) {
        match copy_bytes(data) {
            Ok(data) => send(Message::Open(String::from_utf8_lossy(text).into_owned(), data)),
            Err(error) => bridge::notify(0, "error", &error, &[]),
        }
    }
}

/// # Safety
/// 指针/长度对必须可读直到返回。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dc_drop(
    text: *const u8,
    n: usize,
    data: *const u8,
    len: usize,
    x: f32,
    y: f32,
) {
    if !x.is_finite() || !y.is_finite() {
        return;
    }
    if let (Some(text), Some(data)) = (unsafe { bytes(text, n) }, unsafe { bytes(data, len) }) {
        send(Message::Drop(
            String::from_utf8_lossy(text).into_owned(),
            data.to_vec(),
            x,
            y,
        ));
    }
}

/// # Safety
/// `text`/`n` 必须可读且 `fd` 打开直到返回。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dc_drop_file(text: *const u8, n: usize, fd: i32, x: f32, y: f32) {
    if !x.is_finite() || !y.is_finite() {
        return;
    }
    let Some(text) = (unsafe { bytes(text, n) }) else {
        return;
    };
    match unsafe { file_open::duplicate(fd) } {
        Ok(file) => send(Message::DropFile(
            String::from_utf8_lossy(text).into_owned(),
            file,
            x,
            y,
        )),
        Err(error) => bridge::notify(0, "error", &error, &[]),
    }
}

/// # Safety
/// `ptr`/`len` 为自由文本命令标识。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dc_command(ptr: *const u8, len: usize) {
    let Some(data) = (unsafe { bytes(ptr, len) }) else { return; };
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(data) else { return; };
    let Some(id) = v.get("id").and_then(|v| v.as_str()) else { return; };
    send(Message::Command(
        id.into(),
        v.get("params").cloned().unwrap_or_default(),
    ));
}

/// # Safety
/// `window` 必须是存活的 OHNativeWindow，且已获取一个原生引用；该引用所有权转移给 worker 及其 wgpu surface。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dc_attach(window: usize, w: u32, h: u32) {
    if window != 0 {
        send(Message::Attach(window, w, h));
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn dc_resize(w: u32, h: u32) {
    send(Message::Resize(w, h));
}

#[unsafe(no_mangle)]
pub extern "C" fn dc_detach() {
    bridge::cancel();
    send(Message::Detach);
}

#[unsafe(no_mangle)]
pub extern "C" fn dc_frame() {
    send(Message::Frame);
}

#[unsafe(no_mangle)]
pub extern "C" fn dc_active(active: bool) {
    send(Message::Active(active));
}

#[unsafe(no_mangle)]
pub extern "C" fn dc_close() {
    send(Message::Close);
}

// ===================== 仅 OHOS 宿主逻辑 =====================

#[cfg(target_env = "ohos")]
unsafe extern "C" {
    fn dc_request_vsync();
}

/// 把鸿蒙系统 CJK 面注册进 egui 上下文：`ctx.add_font(FontInsert)` 以 `FontPriority::Lowest`
/// 追加到每个现有字体族链尾——镜像旧 0.20.0 `app.ui_fonts.faces` + 上游
/// `theme::add_fallback_faces` 的行为（最低优先级兜底，只补前序字体缺的字形）。
/// v0.21.0 的 `ui_fonts()` 已是 pub(crate)、`SlideApp.ui_fonts` 字段消失，故改走
/// egui fork 公开的 `Context::add_font`（context.rs）。
#[cfg(target_env = "ohos")]
fn install_cjk_face(ctx: &egui::Context, locale: &str, language: &str) {
    let Some(bytes) = locale::cjk_font_bytes(locale, language) else {
        bridge::notify(0, "diagnostic", "no system CJK font found", &[]);
        return;
    };
    let expected_len = bytes.len();
    // 幻灯片画布文本走 fontdb 塑形（文档字体面 → fallback_for 兜底，mesh 渲染），
    // 不注册进全局字体库中文就是方块——与旧 v0.20.0 `FontDb::global().add_font` 同款。
    let db = deckcraft_fonts::FontDb::global();
    let added = db.add_font(bytes.clone());
    log::info!("[dc] CJK face registered into FontDb (new faces={added})");
    let mut data = egui::FontData::from_owned(bytes);
    // 鸿蒙系统 CJK 面是单 face 的 .ttf（HarmonyOS_Sans_SC/TC），索引 0。
    data.index = 0;
    // 首次 Context::run 之前 ctx.fonts 还是 None（fonts_mut 会 panic），故不能枚举上下文
    // 字体族；直接列出界面实际用到的族：Proportional/Monospace + 主题与 craft 运行时的
    // 命名族 bold/semibold/tab-title。egui 在首个 pass 的 update_fonts_mut 里应用
    // mem.add_fonts：逐族把 CJK 面追加到链尾（Lowest，只补前序字体缺的字形），
    // 镜像旧 0.20.0 theme::add_fallback_faces 的行为。
    let insert: Vec<egui::InsertFontFamily> = [
        egui::FontFamily::Proportional,
        egui::FontFamily::Monospace,
        egui::FontFamily::Name("bold".into()),
        egui::FontFamily::Name("semibold".into()),
        egui::FontFamily::Name("tab-title".into()),
    ]
    .into_iter()
    .map(|family| egui::InsertFontFamily { family, priority: egui::FontPriority::Lowest })
    .collect();
    let family_count = insert.len();
    ctx.add_font(egui::FontInsert::new("hmos-cjk", data, insert));
    log::info!("[dc] CJK fallback installed via ctx.add_font ({expected_len} bytes, {family_count} families)");
    bridge::notify(0, "diagnostic", "CJK font injected via ctx.add_font", &[]);
}

#[cfg(target_env = "ohos")]
fn worker(config: Config, rx: mpsc::Receiver<Message>) {
    bridge::notify(0, "stage", "Rust worker entered", &[]);
    let ctx = egui::Context::default();
    // v0.21.0：`install_ime_pass_hooks` 已删除——IME 由 craft 框架内建（embed::install +
    // 运行时），软键盘显隐仍按 `output.platform_output.ime` 驱动（下方帧循环不变）。
    let form = form_factor::Form::new(&config.device_type, config.width_vp);
    bridge::notify(
        0,
        "diagnostic",
        &format!(
            "form factor {:?}, {:.0} vp, {:?}",
            form.device_type, form.width_vp, form.width_class
        ),
        &[],
    );

    // v0.21.0 宿主缝：Platform 聚合运行时安装规格、Host（文件服务 = OhosFiles 桥接 ArkTS）、
    // 设置位置（沙箱目录，跨启动持久）、帧策略（Native：XComponent 全屏，无原生标题栏整合）。
    // 对齐桌面宿主 `desktop_platform()`：Host::builder(AppInfo).files(...).build()。
    let host = Host::builder(AppInfo {
        id: "deckcraft",
        name: "DeckCraft",
        version: env!("CARGO_PKG_VERSION"),
    })
    .files(Arc::new(OhosFiles::default()))
    .build();
    let install = craft::ui::runtime::InstallSpec::new(
        craft::host::target::ShellInfo::default(),
        Arc::new(craft::window::system::SystemWindows),
    );
    let platform = deckcraft_ui_egui::Platform {
        install,
        host,
        settings: craft::settings::Location::Dir(PathBuf::from(&config.files)),
        intake: None,
        audio_out: None,
        control: None,
        frame: craft::window::policy::Frame::Native,
        at_exit: None,
    };
    let mut app = match SlideApp::new(&ctx, platform) {
        Ok(app) => app,
        Err(error) => {
            bridge::notify(0, "error", &format!("SlideApp::new failed: {error}"), &[]);
            return;
        }
    };
    // 鸿蒙首屏建一份空白演示文稿（与旧版一致）：便于触摸设备立刻进入 ribbon / 画布；
    // 失败则保留上游起始页，不阻塞启动。
    match app.session.execute("file.new", &serde_json::Value::Null) {
        Ok(_) => log::info!("[dc] blank presentation created"),
        Err(error) => log::warn!("[dc] file.new failed, keeping start screen: {error}"),
    }
    // 把鸿蒙系统 CJK 面追加到每个字体族链尾（最低优先级兜底），中文文本才不会显示成方块。
    install_cjk_face(&ctx, &config.system_locale, &config.language);
    bridge::notify(0, "stage", "editor ready", &[]);

    // 起始逻辑帧（无用户输入）：让 app 在宿主登记后先跑一次 logic。
    let _ = ctx.run_logic(&egui::RawInput::default(), |ctx| app.logic(ctx));

    let mut render = match render::Render::new(config.display_p3) {
        Ok(render) => render,
        Err(error) => {
            bridge::notify(0, "error", &error, &[]);
            return;
        }
    };
    let mut active = true;
    let mut visible = false;
    let mut deadline: Option<Instant> = None;
    let started = Instant::now();
    let mut events: Vec<egui::Event> = Vec::new();
    let mut input_state = input::State::default();
    let mut close = false;
    // 软键盘是否已由宿主弹起：避免每帧重复 attach/hide，仅在 egui 文本焦点变化时切换。
    let mut ime_shown = false;

    ctx.set_request_repaint_callback(|info| send(Message::Wake(info.delay)));
    bridge::notify(0, "ready", "Native host initialized", &[]);

    loop {
        let wait = deadline.map(|d| d.saturating_duration_since(Instant::now()));
        let message = match wait {
            Some(wait) => match rx.recv_timeout(wait) {
                Ok(m) => m,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    deadline = None;
                    if active && visible && render.attached() {
                        unsafe { dc_request_vsync() };
                    }
                    continue;
                }
                Err(_) => break,
            },
            None => match rx.recv() {
                Ok(m) => m,
                Err(_) => break,
            },
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || -> Result<(), String> {
                match message {
                    Message::Attach(ptr, w, h) => {
                        visible = w > 0 && h > 0;
                        render.bind(render::Window(ptr), w, h)?;
                        bridge::resume();
                        deadline = Some(Instant::now());
                        // 重连后重置软键盘状态，下一帧按实际焦点重新评估显隐。
                        ime_shown = false;
                        bridge::notify(0, "ready", "Native egui / wgpu GLES", &[]);
                    }
                    Message::Resize(w, h) => {
                        visible = w > 0 && h > 0;
                        render.resize(w, h)?;
                        deadline = Some(Instant::now());
                    }
                    Message::Detach => {
                        visible = false;
                        deadline = None;
                        render.detach();
                        input_state.cancel(&mut events);
                        // 表面销毁时收起软键盘并重置状态，避免重连后状态错乱。
                        ime_shown = false;
                        bridge::notify(0, "ime", "hide", &[]);
                    }
                    Message::Active(value) => {
                        active = value;
                        if active {
                            bridge::resume();
                            deadline = Some(Instant::now());
                        } else {
                            deadline = None;
                            input_state.cancel(&mut events);
                        }
                    }
                    Message::Input(value) => {
                        if value.kind == "system_theme" {
                            let dark = value.text.eq_ignore_ascii_case("dark");
                            appearance::set_dark(dark);
                            deadline = Some(Instant::now());
                            return Ok(());
                        }
                        input_state.push(value, config.scale, &mut events);
                        deadline = Some(Instant::now());
                    }
                    Message::Open(name, data) => {
                        if let Ok(path) = write_temp_file(&config.files, &name, &data) {
                            open_into_app(&mut app, &path);
                        }
                        deadline = Some(Instant::now());
                    }
                    Message::Drop(name, data, _x, _y) => {
                        if let Ok(path) = write_temp_file(&config.files, &name, &data) {
                            open_into_app(&mut app, &path);
                        }
                        deadline = Some(Instant::now());
                    }
                    Message::DropFile(name, file, _x, _y) => {
                        match file_open::read(file) {
                            Ok(data) => {
                                if let Ok(path) = write_temp_file(&config.files, &name, &data) {
                                    open_into_app(&mut app, &path);
                                }
                            }
                            Err(e) => bridge::notify(0, "error", &e, &[]),
                        }
                        deadline = Some(Instant::now());
                    }
                    Message::Close => {
                        bridge::resume();
                        close = true;
                        deadline = Some(Instant::now());
                    }
                    Message::Wake(delay) => {
                        if active && visible {
                            if let Some(next) = Instant::now().checked_add(delay) {
                                deadline = Some(deadline.map_or(next, |d| d.min(next)));
                            }
                        }
                    }
                    Message::Command(id, params) => {
                        // 系统语言在运行时变化时，ArkTS 走 command 通道通知宿主。
                        // 这不是上游命令，不能交给 app.run；改语言标志后请求重绘即可。
                        if id == "host.setLocale" {
                            let locale = params.get("locale").and_then(|v| v.as_str()).unwrap_or("");
                            let language = params.get("language").and_then(|v| v.as_str()).unwrap_or("");
                            i18n::set_locale(locale, language);
                            ctx.request_repaint();
                            bridge::notify(
                                0,
                                "i18n",
                                &format!("locale={locale} language={language} zh={}", i18n::active()),
                                &[],
                            );
                        } else {
                            let result = app.run(&id, params);
                            bridge::notify(
                                0,
                                "command",
                                &format!("{id}: {result:?}"),
                                &[],
                            );
                        }
                        deadline = Some(Instant::now());
                    }
                    Message::Frame => {
                        if !active || !visible {
                            return Ok(());
                        }
                        if !render.attached() {
                            return Ok(());
                        }
                        let size = egui::vec2(
                            render.width as f32 / config.scale,
                            render.height as f32 / config.scale,
                        );
                        let mut raw = egui::RawInput {
                            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                            time: Some(started.elapsed().as_secs_f64()),
                            events: std::mem::take(&mut events),
                            system_theme: appearance::current(),
                            ..Default::default()
                        };
                        let viewport = raw.viewports.entry(egui::ViewportId::ROOT).or_default();
                        viewport.native_pixels_per_point = Some(config.scale);
                        viewport.inner_rect = raw.screen_rect;
                        viewport.focused = Some(true);
                        let validating_close = close;
                        if close {
                            viewport.events.push(egui::ViewportEvent::Close);
                            close = false;
                        }
                        // 上游桌面宿主顺序：raw_input_hook(ctx, raw) 先于 logic / ui。
                        // v0.21.0：`before_input` / `close_path` 已从 SlideApp 移除——关闭决策
                        // 移入 craft 运行时（`embed::logic`，app.logic 内部驱动），无需宿主再调。
                        app.raw_input_hook(&ctx, &mut raw);
                        let output = editor_frame(&ctx, &mut app, raw);
                        for command in &output.platform_output.commands {
                            if let egui::OutputCommand::OpenUrl(url) = command {
                                bridge::notify(0, "url", &url.url, &[]);
                            }
                        }
                        // 软键盘随文本焦点自动弹起/收起：egui 在有文本字段获得焦点时把
                        // `platform_output.ime` 置为 Some（含该字段的 Id / 几何信息），
                        // 宿主据此调用系统输入法框架显隐软键盘。
                        let ime_wanted = output.platform_output.ime.is_some();
                        if ime_wanted != ime_shown {
                            ime_shown = ime_wanted;
                            bridge::notify(0, "ime", if ime_wanted { "show" } else { "hide" }, &[]);
                        }
                        let mut commands = Vec::new();
                        let mut repaint_delay: Option<Duration> = None;
                        if let Some(v) = output.viewport_output.get(&egui::ViewportId::ROOT) {
                            commands.extend(v.commands.clone());
                            repaint_delay = Some(v.repaint_delay);
                        }
                        match close_action(validating_close, &commands) {
                            CloseAction::Confirm => bridge::notify(0, "close", "", &[]),
                            CloseAction::Request => {
                                close = true;
                                deadline = Some(Instant::now());
                            }
                            CloseAction::Cancel | CloseAction::None => {}
                        }
                        let painted = render.paint(&ctx, output)?;
                        if first_frame_marker(painted) {
                            bridge::notify(0, "first_frame", "Native UI presented", &[]);
                        }
                        // 按 egui 的 `repaint_delay` 排下一帧：视口在动时它是 0（连续重绘），
                        // 静止时是一个很大的值或 MAX（等输入/vsync 唤醒），避免空转耗电。
                        if painted && active && visible && render.attached() {
                            deadline = match repaint_delay {
                                Some(delay) if delay.is_zero() => Some(Instant::now()),
                                Some(delay) if delay < Duration::from_secs(3600) => {
                                    Some(Instant::now() + delay)
                                }
                                _ => None,
                            };
                        }
                    }
                }
                Ok(())
            },
        ));
        let _ = result;
    }
}

#[cfg(target_env = "ohos")]
#[allow(dead_code)]
fn first_frame_marker(painted: bool) -> bool {
    use std::sync::atomic::{AtomicBool, Ordering};
    static FIRST: AtomicBool = AtomicBool::new(false);
    if painted && !FIRST.swap(true, Ordering::AcqRel) {
        true
    } else {
        false
    }
}

#[cfg(target_env = "ohos")]
fn editor_frame(
    ctx: &egui::Context,
    app: &mut SlideApp,
    raw: egui::RawInput,
) -> egui::FullOutput {
    // 与上游宿主一致：每个 pass 的首拍都推进一次 `logic`（内含逐帧 tick），随后把 `ui`
    // 画进 CentralPanel。只跑首帧会让界面停摆。
    // v0.21.0：关闭决策已由 craft 运行时内建（`SlideApp::logic` → `embed::logic`：有脏
    // 文档时发 CancelClose 并弹 closing 对话框，守卫完成后发 ViewportCommand::Close），
    // 旧 `app.close_path` 调用移除；下方 close_action 继续观察这两个命令。
    ctx.run_ui(raw, |ui| {
        if ui.ctx().current_pass_index() == 0 {
            app.logic(ui.ctx());
        }
        app.ui(ui);
    })
}

#[cfg(target_env = "ohos")]
#[derive(Debug, PartialEq, Eq)]
enum CloseAction {
    None,
    Request,
    Cancel,
    Confirm,
}

/// DeckCraft 自管未保存文档：`SlideApp::logic` 在有脏文档时发 `CancelClose` 并弹 quit 对话框，
/// 用户确认后 `dialogs/body.rs` 发 `ViewportCommand::Close`。宿主只看这两个命令。
#[cfg(target_env = "ohos")]
fn close_action(validating: bool, commands: &[egui::ViewportCommand]) -> CloseAction {
    if commands.contains(&egui::ViewportCommand::CancelClose) {
        CloseAction::Cancel
    } else if validating {
        CloseAction::Confirm
    } else if commands.contains(&egui::ViewportCommand::Close) {
        CloseAction::Request
    } else {
        CloseAction::None
    }
}

/// 鸿蒙的 `craft::host::Files` 实现（0.20.0 `Services` 五函数闭包的替代者）：
/// - `pick(Open/OpenMany/Folder)`：桥接 ArkTS `'open'` → DocumentViewPicker.select 把授权
///   文件复制进沙箱 `.inbox` 并回传**真实路径** → `Picked::Paths`；`read` 按该路径 std::fs 读。
/// - `pick(Save)`：桥接 ArkTS `'picksave'`（新增分支）→ DocumentViewPicker.save 回传授权
///   URI → `Picked::Saved`；真正落盘由随后的 `write()` 收该 URI、经 `'hostwrite'`（新增
///   分支）桥接 ArkTS fileIo 完成——沙箱外位置 Rust std::fs 写不了。
/// - `save(bytes)`：桥接 `'hostsave'`（ArkTS saveBytes 弹 picker 直接写盘）→ `Picked::Saved`。
///   上游仅在 `browser_saves()=true` 时调用它（鸿蒙为 false），保留完整实现。
/// - pick/save 在 worker 线程同步阻塞等 ArkTS 回包（`bridge::request` 内部即 `rx.recv`），
///   与旧版 file_picker 同一模式；用户取消以 "cancelled" 回包，映射 `Picked::Cancelled`
///   （正常流程，切勿 notify error，否则 ArkTS 弹「原生运行错误」框）。
#[derive(Default)]
struct OhosFiles {
    next: Mutex<u64>,
    answers: Mutex<HashMap<u64, Picked>>,
}

#[cfg(target_env = "ohos")]
impl OhosFiles {
    fn ticket(&self) -> u64 {
        let mut next = self.next.lock().unwrap_or_else(|e| e.into_inner());
        *next += 1;
        *next
    }

    fn store(&self, id: u64, picked: Picked) {
        self.answers.lock().unwrap_or_else(|e| e.into_inner()).insert(id, picked);
    }

    /// 把 bridge 回包归一成 `Picked`：取消 → Cancelled；错误 → Failed（并记日志）。
    fn settle(kind: &str, reply: bridge::Reply, ok: fn(String) -> Picked) -> Picked {
        match reply {
            Ok((text, _bytes)) if !text.is_empty() => ok(text),
            Ok((_text, _bytes)) => {
                log::warn!("[dc] files kind={kind} returned an empty answer");
                Picked::Cancelled
            }
            Err(error) => {
                let lower = error.to_ascii_lowercase();
                if lower.contains("cancel") {
                    log::info!("[dc] files kind={kind} cancelled by user ({error})");
                    Picked::Cancelled
                } else {
                    log::warn!("[dc] files kind={kind} failed: {error}");
                    Picked::Failed(error)
                }
            }
        }
    }
}

#[cfg(target_env = "ohos")]
impl craft::host::Files for OhosFiles {
    fn pick(&self, request: PickRequest) -> PickId {
        let id = self.ticket();
        let picked = match request.kind {
            PickKind::Save => {
                let suggested = request.file_name.clone().unwrap_or_else(|| "Presentation.pptx".to_string());
                log::info!("[dc] files pick(Save) suggested={suggested:?}");
                Self::settle("picksave", bridge::request("picksave", &suggested, &[]), |uri| {
                    Picked::Saved { path: uri.into(), file_type: None }
                })
            }
            // Folder 在鸿蒙没有原生目录选择器，按 Open 处理（尽力而为）。
            PickKind::Open | PickKind::OpenMany | PickKind::Folder => {
                log::info!("[dc] files pick({:?}) purpose={:?}", request.kind, request.purpose);
                Self::settle("open", bridge::request("open", "", &[]), |path| Picked::Paths(vec![path.into()]))
            }
        };
        self.store(id, picked);
        PickId(id)
    }

    fn take_answer(&self, id: PickId) -> Option<Picked> {
        self.answers.lock().unwrap_or_else(|e| e.into_inner()).remove(&id.0)
    }

    fn forget(&self, id: PickId) {
        self.answers.lock().unwrap_or_else(|e| e.into_inner()).remove(&id.0);
    }

    fn pending_pick(&self) -> Option<craft::host::PendingPick> {
        // pick 同步阻塞到 ArkTS 回包为止，不存在「在屏等待」状态。
        None
    }

    fn read(&self, path: &Path) -> Result<Vec<u8>, FileError> {
        std::fs::read(path).map_err(|e| file_error(e, path))
    }

    fn write(&self, path: &Path, bytes: &[u8], _intent: WriteIntent) -> Result<bool, FileError> {
        let text = path.to_string_lossy().into_owned();
        if is_picker_uri(&text) {
            // picker 授权 URI（沙箱外）：Rust std::fs 写不了，桥接 ArkTS fileIo 落盘。
            log::info!("[dc] files write -> hostwrite {text}");
            return match bridge::request("hostwrite", &text, bytes) {
                Ok(_) => Ok(false),
                Err(error) => Err(FileError::Other(error)),
            };
        }
        // 沙箱路径：原子写（temp + rename），与 craft `NoPickFiles` 同款。
        let tmp =
            path.with_extension(format!("{}.tmp", path.extension().and_then(|e| e.to_str()).unwrap_or("")));
        std::fs::write(&tmp, bytes).map_err(|e| file_error(e, path))?;
        std::fs::rename(&tmp, path).map_err(|e| file_error(e, path))?;
        Ok(false)
    }

    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn last_folder(&self, _purpose: &str) -> Option<PathBuf> {
        None
    }

    fn save(&self, request: PickRequest, bytes: Vec<u8>) -> PickId {
        let id = self.ticket();
        let suggested = request.file_name.clone().unwrap_or_else(|| "Presentation.pptx".to_string());
        log::info!("[dc] files save({}) suggested={suggested:?} bytes={}", request.purpose, bytes.len());
        let picked = Self::settle("hostsave", bridge::request("hostsave", &suggested, &bytes), |uri| {
            Picked::Saved { path: uri.into(), file_type: None }
        });
        self.store(id, picked);
        PickId(id)
    }

    fn can_pick(&self) -> bool {
        true
    }

    fn browser_saves(&self) -> bool {
        false
    }
}

/// picker 回传的授权 URI（`file://docs/...`、`media://...`）：std::fs 不认，须桥接 ArkTS。
#[cfg(target_env = "ohos")]
fn is_picker_uri(text: &str) -> bool {
    text.contains("://")
}

/// `std::io::Error` → `craft::host::FileError`，保留路径信息（默认 From 实现会丢成空 PathBuf）。
#[cfg(target_env = "ohos")]
fn file_error(error: std::io::Error, path: &Path) -> FileError {
    match error.kind() {
        std::io::ErrorKind::NotFound => FileError::NotFound(path.to_path_buf()),
        std::io::ErrorKind::PermissionDenied => FileError::PermissionDenied(path.to_path_buf()),
        _ => FileError::Other(error.to_string()),
    }
}

/// 把落沙箱的文件路径交给上游 `SlideApp::open_path`（同步读；大文件后台路径由
/// `pick_and_open` 自己走 `open_path_in_background`）。失败只记日志、不中断帧循环。
#[cfg(target_env = "ohos")]
fn open_into_app(app: &mut SlideApp, path: &str) {
    match app.open_path(path) {
        Ok(_) => log::info!("[dc] open_path ok: {path}"),
        Err(e) => log::warn!("[dc] open_path failed for {path}: {e}"),
    }
}

#[cfg(not(target_env = "ohos"))]
fn worker(_config: Config, _rx: mpsc::Receiver<Message>) {
    bridge::notify(0, "error", "Native host requires an OHOS target", &[]);
}
