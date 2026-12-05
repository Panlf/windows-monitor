//! 右键弹出菜单：自绘分层窗口（UpdateLayeredWindow 逐像素渲染）。
//! Win10 的系统菜单不支持圆角/透明（DWMWA_WINDOW_CORNER_PREFERENCE 是 Win11 API），
//! 因此放弃 TrackPopupMenu，改为与悬浮窗同款的深玻璃画法：
//! 半透明深暖灰渐变 + 抗锯齿圆角 + 白色微光描边 + 圆角 hover 高亮块。

use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, DrawTextW, GetDC,
    ReleaseDC, SelectObject, SetBkMode, SetTextColor, AC_SRC_ALPHA, AC_SRC_OVER,
    ANTIALIASED_QUALITY, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, CLIP_DEFAULT_PRECIS,
    DEFAULT_CHARSET, DIB_RGB_COLORS, DT_LEFT, DT_SINGLELINE, DT_VCENTER, FF_DONTCARE, FW_NORMAL,
    HBITMAP, HFONT, HGDIOBJ, MONITORINFO, MONITOR_DEFAULTTONEAREST, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, GetCursorPos, LoadCursorW, PostMessageW, RegisterClassW,
    SetForegroundWindow, SetWindowPos, ShowWindow, UpdateLayeredWindow, IDC_ARROW, SWP_NOACTIVATE,
    SWP_NOZORDER, SW_HIDE, SW_SHOWNOACTIVATE, ULW_ALPHA, WM_COMMAND, WM_KEYDOWN, WM_KILLFOCUS,
    WM_LBUTTONUP, WM_MOUSEMOVE, WNDCLASSW, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_POPUP,
};

use crate::util;

const CLASS_NAME: &str = "WinMonMenu";

// 几何常量（按 DPI 缩放）
const WIDTH: i32 = 236;
const ITEM_H: i32 = 34;
const SEP_H: i32 = 9;
const PAD_Y: i32 = 6; // 顶部/底部留白
const ROUND_R: i32 = 10; // 菜单整体圆角
const MENU_OP: i32 = 236; // 菜单基础不透明度（留一点透，玻璃感）

/// 菜单项；sep=true 时是分隔线（无文本）
#[derive(Clone)]
pub(crate) struct Item {
    pub id: u32,
    pub text: String,
    pub sep: bool,
}

struct FontCell(HFONT);
unsafe impl Send for FontCell {}
unsafe impl Sync for FontCell {}

struct Cell(HWND);
unsafe impl Send for Cell {}
unsafe impl Sync for Cell {}

static ITEMS: LazyLock<Mutex<Vec<Item>>> = LazyLock::new(|| Mutex::new(Vec::new()));
static OWNER: LazyLock<Mutex<Option<Cell>>> = LazyLock::new(|| Mutex::new(None));
static MENU_HWND: OnceLock<Cell> = OnceLock::new();
static HOVER: AtomicI32 = AtomicI32::new(-1);
static FONT: Mutex<Option<(i32, FontCell)>> = Mutex::new(None);
/// TrackMouseEvent 的 leave 通知是一次性的：鼠标离开后必须重置，下次进入再注册
static MOUSE_TRACKED: AtomicI32 = AtomicI32::new(0);
/// 当前菜单所在显示器的 DPI。必须是模块级单一变量：
/// 若定义在两个函数体内，同名 static 其实是两个独立存储，set_dpi 写入的值 s() 永远读不到。
static DPI: AtomicI32 = AtomicI32::new(96);

// ---- 分层表面：32bpp 顶层向下 DIB（预乘 alpha） ----

struct Surface {
    dc: windows::Win32::Graphics::Gdi::HDC,
    bmp: HBITMAP,
    bits: *mut u8,
    cov: Vec<u8>,
    w: i32,
    h: i32,
}
unsafe impl Send for Surface {}

static SURFACE: Mutex<Option<Surface>> = Mutex::new(None);

fn dpi_of(hwnd: HWND) -> i32 {
    let d = unsafe { GetDpiForWindow(hwnd) };
    if d == 0 {
        96
    } else {
        d as i32
    }
}

fn s(v: i32) -> i32 {
    v * DPI.load(Ordering::Relaxed) / 96
}

fn set_dpi(hwnd: HWND) {
    DPI.store(dpi_of(hwnd), Ordering::Relaxed);
}

fn font() -> HFONT {
    let mut g = util::lock_recover(&FONT);
    let d = dpi_of(menu_hwnd());
    if let Some((cached, f)) = g.as_ref() {
        if *cached == d {
            return f.0;
        }
    }
    let h = unsafe {
        CreateFontW(
            -14 * d / 96,
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            windows::Win32::Graphics::Gdi::OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            FF_DONTCARE.0 as u32,
            PCWSTR(util::wide("Microsoft YaHei UI").as_ptr()),
        )
    };
    if let Some((_, old)) = g.replace((d, FontCell(h))) {
        unsafe {
            let _ = DeleteObject(HGDIOBJ(old.0 .0));
        }
    }
    h
}

fn menu_hwnd() -> HWND {
    // 只读 get：绝不能在这里 get_or_init 占位。
    // OnceLock 一旦被初始化，ensure_window() 里的 set(Cell(h)) 会永远失败（返回值此前被 _ 丢弃），
    // 导致句柄永远是空 → 每次右键都新建窗口（无限增长）、close() 拿不到句柄（菜单不消失）。
    MENU_HWND.get().map(|c| c.0).unwrap_or_default()
}

/// 圆角矩形有向距离场（负值在内部），用于逐像素抗锯齿覆盖度
fn rr_sdf(px: f32, py: f32, w: f32, h: f32, r: f32) -> f32 {
    let hw = w * 0.5;
    let hh = h * 0.5;
    let dx = (px - hw).abs() - (hw - r);
    let dy = (py - hh).abs() - (hh - r);
    let ax = dx.max(0.0);
    let ay = dy.max(0.0);
    (ax * ax + ay * ay).sqrt() + dx.max(dy).min(0.0) - r
}

fn lerp(a: u32, b: u32, t: f32) -> u32 {
    (a as f32 + (b as f32 - a as f32) * t).round() as u32
}

/// 每项的 y 范围（含分隔线）
fn item_rects(items: &[Item]) -> Vec<(i32, i32)> {
    let mut out = Vec::with_capacity(items.len());
    let mut y = s(PAD_Y);
    for it in items {
        let hh = if it.sep { s(SEP_H) } else { s(ITEM_H) };
        out.push((y, y + hh));
        y += hh;
    }
    out
}

fn menu_size(items: &[Item]) -> (i32, i32) {
    let h: i32 = s(PAD_Y) * 2
        + items
            .iter()
            .map(|it| if it.sep { s(SEP_H) } else { s(ITEM_H) })
            .sum::<i32>();
    (s(WIDTH), h)
}

/// 整幅重绘：深玻璃渐变 + 圆角覆盖度 + hover 高亮 + 分隔线 + 文本，最后 ULW 提交
fn render(hwnd: HWND) {
    let items = util::lock_recover(&ITEMS).clone();
    let (w, h) = {
        let mut rc = RECT::default();
        if unsafe { windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut rc) }.is_err()
        {
            return;
        }
        (rc.right, rc.bottom)
    };
    if w <= 0 || h <= 0 {
        return;
    }

    let rects = item_rects(&items);
    let hover = HOVER.load(Ordering::Relaxed);

    // ---- 逐像素画背景 ----
    if !with_surface(w, h, |sf| {
        let r = s(ROUND_R) as f32;
        let (wf, hf) = (w as f32, h as f32);
        let top = (64u32, 60u32, 57u32);
        let bot = (37u32, 34u32, 33u32);
        let opf = MENU_OP as f32 / 255.0;
        let sheen_max = 0.10;
        for y in 0..h {
            let t = if h > 1 {
                y as f32 / (h - 1) as f32
            } else {
                0.0
            };
            let cy = y as f32 + 0.5;
            // SAFETY: bits 指向 w*h*4 字节的 DIB，行索引均在界内
            let row = unsafe { sf.bits.offset(y as isize * w as isize * 4) };
            for x in 0..w {
                let d = rr_sdf(x as f32 + 0.5, cy, wf, hf, r);
                let cov = (0.5 - d).clamp(0.0, 1.0);
                sf.cov[(y * w + x) as usize] = (cov * 255.0) as u8;
                let p = unsafe { row.offset(x as isize * 4) };
                if cov <= 0.0 {
                    unsafe {
                        *p.add(3) = 0;
                    }
                    continue;
                }
                // 基础渐变 + 顶部柔光（与悬浮窗同款，强度略收）
                let (mut br, mut bg, mut bb) = (
                    lerp(top.0, bot.0, t) as f32,
                    lerp(top.1, bot.1, t) as f32,
                    lerp(top.2, bot.2, t) as f32,
                );
                let sheen = (1.0 - t) * (1.0 - t) * sheen_max;
                br += (255.0 - br) * sheen;
                bg += (255.0 - bg) * sheen;
                bb += (255.0 - bb) * sheen;

                // 白色微光描边：距边缘 -0.75px 处最亮
                let glow = (1.0 - (d + 0.75).abs()).clamp(0.0, 1.0) * 0.35;
                br += (255.0 - br) * glow;
                bg += (255.0 - bg) * glow;
                bb += (255.0 - bb) * glow;

                // hover 圆角高亮块（白色 12%）/ 分隔线（白色 30%）
                let mut extra = 0.0f32;
                if let Ok(idx) = usize::try_from(hover) {
                    if let Some(&(y0, y1)) = rects.get(idx) {
                        if !items[idx].sep {
                            let hr = s(ROUND_R - 3) as f32; // hover 圆角
                            let dh = rr_sdf(
                                x as f32 + 0.5 - s(4) as f32,
                                cy - y0 as f32,
                                (w - s(8)) as f32,
                                (y1 - y0 - s(2)) as f32,
                                hr,
                            );
                            if dh < 0.0 {
                                extra = 0.12;
                            }
                        }
                    }
                }
                if extra == 0.0 {
                    // 分隔线：白色 30% 透光细线
                    for (i, it) in items.iter().enumerate() {
                        if it.sep {
                            let (y0, y1) = rects[i];
                            let mid = (y0 + y1) / 2;
                            if y + 1 == mid {
                                extra = 0.30;
                            }
                        }
                    }
                }
                br += (255.0 - br) * extra;
                bg += (255.0 - bg) * extra;
                bb += (255.0 - bb) * extra;

                let a = (cov * opf * 255.0) as u8;
                unsafe {
                    *p.add(0) = (bb * opf) as u8; // 预乘 alpha（BGRA）
                    *p.add(1) = (bg * opf) as u8;
                    *p.add(2) = (br * opf) as u8;
                    *p.add(3) = a;
                }
            }
        }

        // ---- GDI 文本（hover 项亮白，普通项白 92%） ----
        let hdc = sf.dc;
        unsafe {
            SetBkMode(hdc, TRANSPARENT);
            SelectObject(hdc, HGDIOBJ(font().0));
            for (i, it) in items.iter().enumerate() {
                if it.sep {
                    continue;
                }
                let (y0, y1) = rects[i];
                SetTextColor(
                    hdc,
                    windows::Win32::Foundation::COLORREF(0xF4_F4_F4), // RGB(244,244,244)
                );
                let mut tr = RECT {
                    left: s(14),
                    top: y0,
                    right: w - s(10),
                    bottom: y1,
                };
                let mut t = util::wide(&it.text);
                let _ = DrawTextW(hdc, &mut t, &mut tr, DT_LEFT | DT_SINGLELINE | DT_VCENTER);
            }
        }

        // ---- 恢复/校正 alpha：GDI 文本像素保持背景 alpha，并把 RGB 压回预乘 ----
        let n = (sf.w * sf.h) as usize;
        for i in 0..n {
            let c = sf.cov[i] as u32;
            if c > 0 {
                let a = (MENU_OP as u32 * c / 255) as u8;
                unsafe {
                    let p = sf.bits.add(i * 4);
                    *p.add(0) = (*p.add(0)).min(a);
                    *p.add(1) = (*p.add(1)).min(a);
                    *p.add(2) = (*p.add(2)).min(a);
                    *p.add(3) = a;
                }
            }
        }
    }) {
        return;
    }

    // ---- ULW 提交 ----
    let g = util::lock_recover(&SURFACE);
    let Some(sf) = g.as_ref() else { return };
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: 255,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    let size = SIZE { cx: w, cy: h };
    let src = POINT { x: 0, y: 0 };
    unsafe {
        let _ = UpdateLayeredWindow(
            hwnd,
            None,
            None,
            Some(&size),
            Some(sf.dc),
            Some(&src),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );
    }
}

/// 在与窗口尺寸匹配的 DIB 表面上执行绘制；尺寸不符时重建
fn with_surface(w: i32, h: i32, f: impl FnOnce(&mut Surface)) -> bool {
    let mut g = match SURFACE.lock() {
        Ok(g) => g,
        Err(_) => return false,
    };
    if let Some(sf) = g.as_mut() {
        if sf.w == w && sf.h == h {
            f(sf);
            return true;
        }
    }
    if let Some(old) = g.take() {
        unsafe {
            let _ = DeleteDC(old.dc);
            let _ = DeleteObject(HGDIOBJ(old.bmp.0));
        }
    }
    unsafe {
        let screen = GetDC(None);
        let mut bmi = BITMAPINFO::default();
        bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w;
        bmi.bmiHeader.biHeight = -h;
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB.0;
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let bmp = match CreateDIBSection(Some(screen), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(b) => b,
            Err(_) => {
                let _ = ReleaseDC(None, screen);
                return false;
            }
        };
        let dc = CreateCompatibleDC(Some(screen));
        let _ = ReleaseDC(None, screen);
        let _ = SelectObject(dc, HGDIOBJ(bmp.0));
        let mut sf = Surface {
            dc,
            bmp,
            bits: bits as *mut u8,
            cov: vec![0; (w * h) as usize],
            w,
            h,
        };
        f(&mut sf);
        *g = Some(sf);
        true
    }
}

// ---- 交互 ----

fn hit_item(items: &[Item], y: i32) -> Option<usize> {
    for (i, &(y0, y1)) in item_rects(items).iter().enumerate() {
        if y >= y0 && y < y1 {
            return Some(i);
        }
    }
    None
}

fn close() {
    HOVER.store(-1, Ordering::Relaxed);
    let h = menu_hwnd();
    if !h.is_invalid() {
        unsafe {
            let _ = ShowWindow(h, SW_HIDE);
        }
    }
}

fn activate(idx: usize) {
    let id = util::lock_recover(&ITEMS).get(idx).map(|it| it.id);
    util::debug_log(&format!("菜单：点击项 idx={} id={:?}", idx, id));
    close();
    if let Some(id) = id {
        if id != 0 {
            let owner = util::lock_recover(&OWNER).as_ref().map(|c| c.0);
            if let Some(ow) = owner {
                unsafe {
                    let _ = PostMessageW(Some(ow), WM_COMMAND, WPARAM(id as usize), LPARAM(0));
                }
            }
        }
    }
}

/// 弹出菜单（在鼠标位置，底部对齐光标；位置钳回工作区内）
pub(crate) fn show(owner: HWND) {
    let rec = super::with_ctx(|ctx| {
        matches!(
            *util::lock_recover(&ctx.shared.status),
            crate::sampler::Status::Recording { .. }
        )
    })
    .unwrap_or(false);
    let visible_now = super::with_ctx(|ctx| ctx.config.overlay_visible).unwrap_or(true);

    let items: Vec<Item> = vec![
        Item {
            id: super::CMD_SETTINGS,
            text: "设置(&S)".into(),
            sep: false,
        },
        Item {
            id: super::CMD_TOGGLE_OVERLAY,
            text: if visible_now {
                "隐藏悬浮窗(&H)".into()
            } else {
                "显示悬浮窗(&H)".into()
            },
            sep: false,
        },
        Item {
            id: 0,
            text: String::new(),
            sep: true,
        },
        Item {
            id: if rec {
                super::CMD_STOP_RECORD
            } else {
                super::CMD_START_RECORD
            },
            text: if rec {
                "停止记录(&T)".into()
            } else {
                "开始记录(&R)".into()
            },
            sep: false,
        },
        Item {
            id: super::CMD_REPORT,
            text: "生成分析报告(&G)".into(),
            sep: false,
        },
        Item {
            id: super::CMD_OPEN_DIR,
            text: "打开日志目录(&O)".into(),
            sep: false,
        },
        Item {
            id: 0,
            text: String::new(),
            sep: true,
        },
        Item {
            id: super::CMD_EXIT,
            text: "退出(&X)".into(),
            sep: false,
        },
    ];
    // 首项恒为 CMD_SETTINGS（非分隔线），无需再做"首项分隔线"去除判断。
    *util::lock_recover(&ITEMS) = items;
    *util::lock_recover(&OWNER) = Some(Cell(owner));
    HOVER.store(-1, Ordering::Relaxed);

    unsafe {
        let h = ensure_window();
        set_dpi(h);
        let (w, hgt) = menu_size(&util::lock_recover(&ITEMS));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        // 底部对齐光标（菜单在光标上方），钳回最近显示器工作区
        let hmon = windows::Win32::Graphics::Gdi::MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let mut x = pt.x;
        let mut y = pt.y - hgt - 4;
        if windows::Win32::Graphics::Gdi::GetMonitorInfoW(hmon, &mut mi).as_bool() {
            let rc = &mi.rcWork;
            x = x.min(rc.right - w).max(rc.left);
            if y < rc.top {
                y = (pt.y + 4).min(rc.bottom - hgt); // 放不下就挪到光标下方
            }
        }
        let _ = SetWindowPos(h, None, x, y, w, hgt, SWP_NOACTIVATE | SWP_NOZORDER);
        render(h);
        let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
        // 借焦点收 outside-click：菜单失焦即关闭
        let _ = SetForegroundWindow(h);
    }
}

fn ensure_window() -> HWND {
    let existing = menu_hwnd();
    if !existing.is_invalid() {
        return existing;
    }
    unsafe {
        let hinstance: windows::Win32::Foundation::HINSTANCE =
            GetModuleHandleW(None).unwrap_or_default().into();
        let cls = util::wide(CLASS_NAME);
        let wc = WNDCLASSW {
            style: Default::default(),
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: super::app_icon(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: windows::Win32::Graphics::Gdi::HBRUSH(std::ptr::null_mut()),
            lpszMenuName: windows::core::w!(""),
            lpszClassName: PCWSTR(cls.as_ptr()),
        };
        RegisterClassW(&wc);
        let h = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            PCWSTR(cls.as_ptr()),
            windows::core::w!(""),
            WS_POPUP,
            0,
            0,
            s(WIDTH),
            100,
            None,
            None,
            Some(hinstance),
            None,
        )
        .expect("创建菜单窗口失败");
        let _ = MENU_HWND.set(Cell(h));
        h
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEMOVE => {
            // 客户区坐标 → 项索引
            let y = (lparam.0 >> 16) as i32 as i16 as i32;
            let idx = hit_item(&util::lock_recover(&ITEMS), y)
                .map(|i| i as i32)
                .unwrap_or(-1);
            if HOVER.swap(idx, Ordering::Relaxed) != idx {
                render(hwnd);
            }
            // 进入窗口时注册一次 leave 跟踪（一次性通知，离开后重置待下次注册）
            if MOUSE_TRACKED.swap(1, Ordering::Relaxed) == 0 {
                let mut tmi = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut tmi);
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            MOUSE_TRACKED.store(0, Ordering::Relaxed);
            if HOVER.swap(-1, Ordering::Relaxed) != -1 {
                render(hwnd);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let y = (lparam.0 >> 16) as i32 as i16 as i32;
            // 先取出命中项并让 ITEMS 锁的 guard 在本语句结束就释放：
            // if let 临时值会活到整个分支末尾，activate() 内部也要锁 ITEMS，
            // 同一线程重入不可重入的 Mutex 会直接死锁（表现为点菜单卡死）。
            let hit = hit_item(&util::lock_recover(&ITEMS), y);
            if let Some(idx) = hit {
                activate(idx);
            } else {
                close();
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            // VK_ESCAPE=27 / VK_RETURN=13 / VK_UP=38 / VK_DOWN=40
            match wparam.0 as u16 {
                27 => {
                    close();
                    LRESULT(0)
                }
                13 => {
                    let h = HOVER.load(Ordering::Relaxed);
                    if h >= 0 {
                        activate(h as usize);
                    } else {
                        close();
                    }
                    LRESULT(0)
                }
                38 | 40 => {
                    let items = util::lock_recover(&ITEMS);
                    let n = items.len() as i32;
                    let cur = HOVER.load(Ordering::Relaxed);
                    let dir = if wparam.0 as u16 == 38 { -1 } else { 1 };
                    let mut next = if cur < 0 {
                        if dir > 0 {
                            0
                        } else {
                            n - 1
                        }
                    } else {
                        cur + dir
                    };
                    // 跳过分隔线
                    while (0..n).contains(&next) && items[next as usize].sep {
                        next += dir;
                    }
                    if !(0..n).contains(&next) {
                        next = cur;
                    }
                    drop(items);
                    if HOVER.swap(next, Ordering::Relaxed) != next {
                        render(hwnd);
                    }
                    LRESULT(0)
                }
                _ => LRESULT(0),
            }
        }
        WM_KILLFOCUS => {
            close();
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
