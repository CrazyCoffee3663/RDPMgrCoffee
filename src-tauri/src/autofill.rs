//! Автозаполнение веб-вкладок по записям хранилища (аналог расширения Bitwarden).
//!
//! В каждый документ главной рамки web-view внедряется скрипт (`autofill.js`,
//! `WebviewBuilder::initialization_script`): он находит поля логина/пароля и по фокусу
//! просит хост показать список подходящих записей. Список рисует САМ МЕНЕДЖЕР своим
//! native-окном поверх WebView (как список расширения — вне досягаемости страницы):
//! страницу нельзя ни подделать клик по списку, ни запросить секрет напрямую.
//! Обмен с хостом — через WebView2 web-message (объекты JSON; строковые сообщения не
//! трогаем, их слушает IPC wry/tauri):
//!   страница → хост: {t:"af-req", u, rect, dpr}  — список для адреса u у поля rect;
//!   страница → хост: {t:"af-close"}              — фокус ушёл/скролл/Esc: спрятать список;
//!   хост → страница: {t:"af-fill", user, pass}   — после клика пользователя по списку.
//!
//! Безопасность: пароль выдаётся только по клику в окне менеджера по записи из списка,
//! выданного для этого же хоста страницы; URI записи повторно сверяется с хостом на
//! выдаче. Заблокированное хранилище кандидатов не даёт. Подобраны только записи-логины
//! с http/https-адресом того же хоста (www. и порт не учитываются, поддомены — разные хосты).

use serde::Serialize;
use tauri::{AppHandle, Manager};

use crate::bw::{Vault, VaultView};

/// Скрипт страницы; внедряется сборщиком web-view в каждый документ главной рамки.
pub fn script() -> &'static str {
    include_str!("autofill.js")
}

#[derive(Default)]
struct Pending {
    host: String,
    ids: Vec<String>,
}

/// Последний выданный список: клик по списку относится только к нему и к тому же хосту.
static PENDING: std::sync::Mutex<Pending> = std::sync::Mutex::new(Pending { host: String::new(), ids: Vec::new() });

/// Навигация на другую страницу: выданный список больше не действителен.
pub fn forget(app: &AppHandle) {
    if let Ok(mut p) = PENDING.lock() {
        *p = Pending::default();
    }
    close_popup(app);
}

/// Хост страницы/адреса записи в нижнем регистре, без trailing dot и без www.
fn norm_host(h: &str) -> String {
    let h = h.trim().to_ascii_lowercase();
    let h = h.trim_end_matches('.');
    h.strip_prefix("www.").unwrap_or(h).to_string()
}

/// Хост адреса записи: схемы нет — считаем https (как импорт Bitwarden без схемы).
fn uri_host(uri: &str) -> Option<String> {
    let t = uri.trim();
    let p = crate::conn::parse_uri(t).or_else(|| crate::conn::parse_uri(&format!("https://{t}")))?;
    if !matches!(p.scheme.as_str(), "http" | "https") {
        return None;
    }
    Some(norm_host(&p.host))
}

/// Хост текущего адреса страницы (http/https), иначе None.
pub fn page_host(url: &str) -> Option<String> {
    let p = crate::conn::parse_uri(url.trim())?;
    if !matches!(p.scheme.as_str(), "http" | "https") {
        return None;
    }
    Some(norm_host(&p.host))
}

/// Запись подходит странице: логин с http/https-адресом того же хоста.
fn item_matches(kind: u8, uris: &[String], host: &str) -> bool {
    kind == 1 && uris.iter().any(|u| uri_host(u).as_deref() == Some(host))
}

#[derive(Serialize, Clone)]
struct Cand {
    id: String,
    name: String,
    user: String,
}

/// Записи-логины, чей http/https-адрес совпадает с хостом страницы.
fn candidates(view: &VaultView, host: &str) -> Vec<Cand> {
    view.items
        .iter()
        .filter(|it| item_matches(it.kind, &it.uris, host))
        .map(|it| Cand { id: it.id.clone(), name: it.name.clone(), user: it.username.clone() })
        .collect()
}

#[derive(serde::Deserialize)]
struct Rect {
    x: f64,
    y: f64,
    w: f64,
}

#[derive(serde::Deserialize)]
struct Req {
    t: String,
    u: String,
    rect: Option<Rect>,
    dpr: Option<f64>,
}

/// Ответ странице: PostWebMessageAsJson только из главного потока (UI-поток WebView2).
fn post(app: &AppHandle, value: serde_json::Value) {
    let json = value.to_string();
    let a = app.clone();
    let _ = app.run_on_main_thread(move || {
        let Some(wv) = a.get_webview(crate::web::WEB) else { return };
        let _ = wv.with_webview(move |pw| unsafe {
            if let Ok(w) = pw.controller().CoreWebView2() {
                let _ = w.PostWebMessageAsJson(&windows::core::HSTRING::from(json.as_str()));
            }
        });
    });
}

/// Выдача секрета после клика пользователя по native-списку менеджера.
async fn fill(app: AppHandle, host: String, id: String) {
    let vault = app.state::<Vault>();
    let Ok(cs) = vault.conn_secret(&id).await else { return };
    if !item_matches(cs.item.kind, &cs.item.uris, &host) {
        return;
    }
    let (mut user, mut pass) = (cs.item.username.clone(), cs.password.clone());
    // Запись-подключение может брать учётные данные из записи-ссылки (credential=)
    if user.is_empty() || pass.is_empty() {
        if let Some(r) = cs.fields.iter().find(|f| f.name.eq_ignore_ascii_case("credential")).and_then(|f| f.value.clone()) {
            if let Ok(rid) = vault.resolve_ref(&r).await {
                if let Ok(rc) = vault.conn_secret(&rid).await {
                    if user.is_empty() {
                        user = rc.item.username;
                    }
                    if pass.is_empty() {
                        pass = rc.password;
                    }
                }
            }
        }
    }
    crate::web::diag(format!("af-fill id={} host={} user={}", id, host, !user.is_empty()));
    post(&app, serde_json::json!({ "t": "af-fill", "user": user, "pass": pass }));
}

async fn handle(app: AppHandle, json: String) {
    let Ok(req) = serde_json::from_str::<Req>(&json) else { return };
    match req.t.as_str() {
        "af-hello" => crate::web::diag(format!("af-hello url={}", req.u)),
        "af-close" => close_popup(&app),
        "af-req" => {
            let Some(host) = page_host(&req.u) else {
                crate::web::diag(format!("af-req badurl {}", req.u));
                return;
            };
            let vault = app.state::<Vault>();
            let Ok(view) = vault.view().await else {
                crate::web::diag("af-req locked".into());
                return;
            };
            let cands = candidates(&view, &host);
            crate::web::diag(format!("af-req host={} cands={}", host, cands.len()));
            if let Ok(mut p) = PENDING.lock() {
                p.host = host.clone();
                p.ids = cands.iter().map(|c| c.id.clone()).collect();
            }
            if cands.is_empty() {
                close_popup(&app);
            } else {
                let rect = req.rect.unwrap_or(Rect { x: 0.0, y: 0.0, w: 240.0 });
                show_popup(&app, &host, &cands, &rect, req.dpr.unwrap_or(1.0));
            }
        }
        _ => {}
    }
}

/// Повесить приём web-message на web-view (один раз при создании).
pub fn hook(app: &AppHandle) {
    #[cfg(windows)]
    {
        use std::sync::atomic::{AtomicBool, Ordering};
        use webview2_com::{take_pwstr, WebMessageReceivedEventHandler};
        use windows::core::PWSTR;
        static HOOKED: AtomicBool = AtomicBool::new(false);
        if HOOKED.swap(true, Ordering::SeqCst) {
            return;
        }
        let Some(wv) = app.get_webview(crate::web::WEB) else { return };
        let a = app.clone();
        let _ = wv.with_webview(move |pw| unsafe {
            let Ok(w) = pw.controller().CoreWebView2() else {
                // Контроллер ещё не готов: разрешить повторную попытку на page load
                HOOKED.store(false, Ordering::SeqCst);
                return;
            };
            let a2 = a.clone();
            let mut token = 0i64;
            let hooked = w.add_WebMessageReceived(
                &WebMessageReceivedEventHandler::create(Box::new(move |_s, args| {
                    let Some(args) = args else { return Ok(()) };
                    let mut raw = PWSTR::null();
                    let json = if args.TryGetWebMessageAsString(&mut raw).is_ok() {
                        take_pwstr(raw)
                    } else {
                        let mut j = PWSTR::null();
                        if args.WebMessageAsJson(&mut j).is_err() {
                            return Ok(());
                        }
                        take_pwstr(j)
                    };
                    if !json.contains("af-") {
                        return Ok(());
                    }
                    crate::web::diag(format!("af-msg {}", json.chars().take(160).collect::<String>()));
                    let a3 = a2.clone();
                    let _ = tauri::async_runtime::spawn(async move { handle(a3, json).await });
                    Ok(())
                })),
                &mut token,
            );
            crate::web::diag(format!("af-hook ok={}", hooked.is_ok()));
        });
    }
    #[cfg(not(windows))]
    let _ = app;
}

// ---------- Палитра из темы приложения ----------

/// Цвета текущей темы (фронтенд резолвит CSS-переменные и шлёт их командой af_palette).
#[derive(Clone, Copy)]
pub struct Palette {
    pub sunken: windows::Win32::Foundation::COLORREF,
    pub panel: windows::Win32::Foundation::COLORREF,
    pub hover: windows::Win32::Foundation::COLORREF,
    pub active: windows::Win32::Foundation::COLORREF,
    pub border: windows::Win32::Foundation::COLORREF,
    pub text: windows::Win32::Foundation::COLORREF,
    pub muted: windows::Win32::Foundation::COLORREF,
    pub faint: windows::Win32::Foundation::COLORREF,
    pub accent: windows::Win32::Foundation::COLORREF,
}

/// Стоковая тёмная тема app.css (COLORREF = 0x00BBGGRR).
impl Default for Palette {
    fn default() -> Self {
        use windows::Win32::Foundation::COLORREF as C;
        Palette {
            sunken: C(0x00191412),
            panel: C(0x00261f1c),
            hover: C(0x00332a26),
            active: C(0x004f3123),
            border: C(0x004c403a),
            text: C(0x00eee7e4),
            muted: C(0x00b4a29a),
            faint: C(0x0085736b),
            accent: C(0x00ff8c4f),
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaletteInput {
    sunken: String,
    panel: String,
    hover: String,
    active: String,
    border_strong: String,
    text: String,
    muted: String,
    faint: String,
    accent: String,
}

/// "rgb(r, g, b)" / "rgba(...)" / "#rrggbb" → COLORREF; мусор → None.
fn parse_color(s: &str) -> Option<windows::Win32::Foundation::COLORREF> {
    use windows::Win32::Foundation::COLORREF;
    let t = s.trim();
    let (r, g, b) = if let Some(h) = t.strip_prefix('#') {
        if h.len() != 6 {
            return None;
        }
        (u32::from_str_radix(&h[0..2], 16).ok()?, u32::from_str_radix(&h[2..4], 16).ok()?, u32::from_str_radix(&h[4..6], 16).ok()?)
    } else {
        let inner = t.strip_prefix("rgb(").or_else(|| t.strip_prefix("rgba("))?.strip_suffix(')')?;
        let mut it = inner.split(',').map(|x| x.trim().parse::<f64>().ok());
        (it.next()?? as u32, it.next()?? as u32, it.next()?? as u32)
    };
    Some(COLORREF((b.min(255) << 16) | (g.min(255) << 8) | r.min(255)))
}

pub fn set_palette(inp: PaletteInput) {
    let d = Palette::default();
    let p = Palette {
        sunken: parse_color(&inp.sunken).unwrap_or(d.sunken),
        panel: parse_color(&inp.panel).unwrap_or(d.panel),
        hover: parse_color(&inp.hover).unwrap_or(d.hover),
        active: parse_color(&inp.active).unwrap_or(d.active),
        border: parse_color(&inp.border_strong).unwrap_or(d.border),
        text: parse_color(&inp.text).unwrap_or(d.text),
        muted: parse_color(&inp.muted).unwrap_or(d.muted),
        faint: parse_color(&inp.faint).unwrap_or(d.faint),
        accent: parse_color(&inp.accent).unwrap_or(d.accent),
    };
    #[cfg(windows)]
    {
        *popup::PALETTE.lock().unwrap() = p;
        popup::reset_ctl_brush();
    }
    #[cfg(not(windows))]
    let _ = p;
}

#[cfg(test)]
mod palette_tests {
    use super::*;

    #[test]
    fn parse_colors() {
        assert_eq!(parse_color("rgb(28, 31, 38)").unwrap().0, 0x00261f1c);
        assert_eq!(parse_color("rgba(79, 140, 255, 0.16)").unwrap().0, 0x00ff8c4f);
        assert_eq!(parse_color("#1c1f26").unwrap().0, 0x00261f1c);
        assert!(parse_color("color-mix(in srgb, red 50%, blue)").is_none());
        assert!(parse_color("").is_none());
    }
}

// ---------- Native-список поверх WebView (главный поток) ----------

#[cfg(windows)]
mod popup {
    use super::{fill, Cand, Palette, Rect};
    use std::sync::atomic::{AtomicI32, AtomicIsize, AtomicU32, Ordering};
    use std::sync::{Mutex, Once};
    use tauri::{AppHandle, Manager};
    use windows::core::w;
    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, ClientToScreen, CreateFontW, CreatePen, CreateRoundRectRgn, CreateSolidBrush, DeleteObject, EndPaint, FillRect,
        GetStockObject, InvalidateRect, RoundRect, SelectObject, SetBkColor, SetBkMode, SetTextColor, SetWindowRgn, TextOutW,
        CLEARTYPE_QUALITY, DEFAULT_CHARSET, FONT_CLIP_PRECISION, FONT_OUTPUT_PRECISION, HBRUSH, HDC, HFONT, NULL_BRUSH, PAINTSTRUCT,
        PS_SOLID, TRANSPARENT,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, MEASUREITEMSTRUCT, ODS_SELECTED};
    use windows::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, CreateWindowExW, DefWindowProcW, DestroyWindow, LoadCursorW, RegisterClassW, SendMessageW, SetWindowLongPtrW,
        SetWindowPos, ShowWindow, CS_DROPSHADOW, GWLP_WNDPROC, IDC_ARROW, LB_ADDSTRING, LB_GETCURSEL, LB_ITEMFROMPOINT,
        LB_SETCURSEL, LBN_SELCHANGE, LBS_NOINTEGRALHEIGHT, LBS_NOTIFY, LBS_OWNERDRAWFIXED, MA_NOACTIVATE,
        SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, WINDOW_STYLE, WM_COMMAND, WM_CTLCOLORLISTBOX, WM_DRAWITEM,
        WM_ERASEBKGND, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MEASUREITEM, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_PAINT,
        WM_SETFOCUS, WNDCLASSW, WNDPROC, WS_CHILD,
        WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE, WS_VSCROLL, HWND_TOPMOST,
    };

    struct Popup {
        hwnd: isize,
        ids: Vec<String>,
        host: String,
        app: AppHandle,
    }

    static POPUP: Mutex<Option<Popup>> = Mutex::new(None);
    pub static PALETTE: Mutex<Palette> = Mutex::new(Palette {
        sunken: COLORREF(0x00191412),
        panel: COLORREF(0x00261f1c),
        hover: COLORREF(0x00332a26),
        active: COLORREF(0x004f3123),
        border: COLORREF(0x004c403a),
        text: COLORREF(0x00eee7e4),
        muted: COLORREF(0x00b4a29a),
        faint: COLORREF(0x0085736b),
        accent: COLORREF(0x00ff8c4f),
    });
    static ORIG_LB: Mutex<Option<isize>> = Mutex::new(None);
    static ROWS: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
    static FONTS: Mutex<(isize, isize, isize)> = Mutex::new((0, 0, 0));
    static HOT: AtomicI32 = AtomicI32::new(-1);
    static CTL_BRUSH: AtomicIsize = AtomicIsize::new(0);
    static SCALE: AtomicU32 = AtomicU32::new(100);
    static ROW_H: AtomicI32 = AtomicI32::new(42);
    static HEADER_H: AtomicI32 = AtomicI32::new(26);

    /// CSS-пиксели → физические с учётом дробного масштаба (SCALE = проценты)
    fn px(v: i32) -> i32 {
        (v * SCALE.load(Ordering::Relaxed) as i32) / 100
    }

    fn brush(c: COLORREF) -> HBRUSH {
        unsafe { CreateSolidBrush(c) }
    }

    fn wide(s: &windows::core::HSTRING) -> &[u16] {
        unsafe { std::slice::from_raw_parts(s.as_ptr(), s.len()) }
    }

    // Listbox не должен забирать фокус: иначе при уничтожении списка фокус возвращается
    // в поле страницы, focusin открывает список заново и окно «не пропадает после выбора».
    // Клик обрабатываем сами (LB_ITEMFROMPOINT → LB_SETCURSEL → WM_COMMAND родителю):
    // штатная обработка кнопки в owner-draw listbox гоняет фокус и не даёт стабильного выбора.
    unsafe extern "system" fn lb_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        match msg {
            WM_SETFOCUS => return LRESULT(0),
            WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
            WM_LBUTTONDOWN => {
                let r = SendMessageW(hwnd, LB_ITEMFROMPOINT, None, Some(lp)).0;
                if (r >> 16) & 0xffff == 0 {
                    let idx = (r & 0xffff) as i32;
                    crate::web::diag(format!("af-click idx={}", idx));
                    let _ = SendMessageW(hwnd, LB_SETCURSEL, Some(WPARAM(idx as usize)), None);
                    let id = windows::Win32::UI::WindowsAndMessaging::GetDlgCtrlID(hwnd);
                    let parent = windows::Win32::UI::WindowsAndMessaging::GetParent(hwnd).ok();
                    let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                        parent,
                        WM_COMMAND,
                        WPARAM(((LBN_SELCHANGE as usize) << 16) | id as usize),
                        LPARAM(hwnd.0 as isize),
                    );
                }
                return LRESULT(0);
            }
            WM_LBUTTONUP | WM_LBUTTONDBLCLK => return LRESULT(0),
            WM_MOUSEMOVE => {
                let r = SendMessageW(hwnd, LB_ITEMFROMPOINT, None, Some(lp)).0;
                let idx = if (r >> 16) & 0xffff != 0 { -1 } else { (r & 0xffff) as i32 };
                if HOT.swap(idx, Ordering::Relaxed) != idx {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            _ => {}
        }
        let orig = ORIG_LB.lock().unwrap().unwrap_or(0);
        if orig == 0 {
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        CallWindowProcW(std::mem::transmute::<isize, WNDPROC>(orig), hwnd, msg, wp, lp)
    }

    unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        match msg {
            // Клик по списку не должен активировать окно (фокус остаётся в поле страницы),
            // но и не должен съеждаться: MA_NOACTIVATE пропускает сообщение в listbox
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_ERASEBKGND => LRESULT(1),
            WM_CTLCOLORLISTBOX => {
                let pal = *PALETTE.lock().unwrap();
                let hdc = HDC(wp.0 as _);
                let _ = SetBkColor(hdc, pal.panel);
                let _ = SetTextColor(hdc, pal.text);
                let mut b = CTL_BRUSH.load(Ordering::Relaxed);
                if b == 0 {
                    b = brush(pal.panel).0 as isize;
                    CTL_BRUSH.store(b, Ordering::Relaxed);
                }
                LRESULT(b)
            }
            WM_MEASUREITEM => {
                let mi = &mut *(lp.0 as *mut MEASUREITEMSTRUCT);
                mi.itemHeight = ROW_H.load(Ordering::Relaxed) as u32;
                LRESULT(1)
            }
            WM_DRAWITEM => {
                let di = &*(lp.0 as *const DRAWITEMSTRUCT);
                let pal = *PALETTE.lock().unwrap();
                let hdc = di.hDC;
                let rc = di.rcItem;
                let bg = if di.itemState.0 & ODS_SELECTED.0 != 0 {
                    pal.active
                } else if HOT.load(Ordering::Relaxed) == di.itemID as i32 {
                    pal.hover
                } else {
                    pal.panel
                };
                let b = brush(bg);
                let _ = FillRect(hdc, &rc, b);
                let _ = DeleteObject(b.into());
                if di.itemID == u32::MAX {
                    return LRESULT(1);
                }
                let pad = px(12);
                if di.itemState.0 & ODS_SELECTED.0 != 0 {
                    let bar = RECT { left: rc.left + px(3), top: rc.top + px(7), right: rc.left + px(6), bottom: rc.bottom - px(7) };
                    let ab = brush(pal.accent);
                    let _ = FillRect(hdc, &bar, ab);
                    let _ = DeleteObject(ab.into());
                }
                let rows = ROWS.lock().unwrap();
                if let Some((name, user)) = rows.get(di.itemID as usize) {
                    let fonts = *FONTS.lock().unwrap();
                    let _ = SetBkMode(hdc, TRANSPARENT);
                    let old = SelectObject(hdc, HFONT(fonts.0 as _).into());
                    let _ = SetTextColor(hdc, pal.text);
                    let hn = windows::core::HSTRING::from(name.as_str());
                    let _ = TextOutW(hdc, rc.left + pad, rc.top + px(7), wide(&hn));
                    if !user.is_empty() {
                        let _ = SelectObject(hdc, HFONT(fonts.1 as _).into());
                        let _ = SetTextColor(hdc, pal.muted);
                        let hu = windows::core::HSTRING::from(user.as_str());
                        let _ = TextOutW(hdc, rc.left + pad, rc.top + px(24), wide(&hu));
                    }
                    let _ = SelectObject(hdc, old);
                }
                LRESULT(1)
            }
            WM_PAINT => {
                let pal = *PALETTE.lock().unwrap();
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                let mut rc = RECT::default();
                let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut rc);
                let b = brush(pal.panel);
                let _ = FillRect(hdc, &rc, b);
                let _ = DeleteObject(b.into());
                let fonts = *FONTS.lock().unwrap();
                let old = SelectObject(hdc, HFONT(fonts.2 as _).into());
                let _ = SetBkMode(hdc, TRANSPARENT);
                let _ = SetTextColor(hdc, pal.faint);
                let ht = windows::core::HSTRING::from("RDPMgrCoffee");
                let _ = TextOutW(hdc, px(12), px(8), wide(&ht));
                let _ = SelectObject(hdc, old);
                let pen = CreatePen(PS_SOLID, 1, pal.border);
                let oldp = SelectObject(hdc, pen.into());
                let oldb = SelectObject(hdc, GetStockObject(NULL_BRUSH));
                let _ = RoundRect(hdc, 0, 0, rc.right, rc.bottom, px(10), px(10));
                let _ = SelectObject(hdc, oldb);
                let _ = SelectObject(hdc, oldp);
                let _ = DeleteObject(pen.into());
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_COMMAND => {
                if ((wp.0 >> 16) & 0xffff) as u32 == LBN_SELCHANGE {
                    let lb = HWND(lp.0 as _);
                    let sel = SendMessageW(lb, LB_GETCURSEL, None, None).0;
                    crate::web::diag(format!("af-cmd sel={}", sel));
                    let job = POPUP.lock().ok().and_then(|g| {
                        g.as_ref().and_then(|p| p.ids.get(sel.max(0) as usize).cloned().map(|id| (p.app.clone(), p.host.clone(), id)))
                    });
                    close_sync();
                    if let Some((app, host, id)) = job {
                        let _ = tauri::async_runtime::spawn(async move { fill(app, host, id).await });
                    }
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }

    fn register() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let wc = WNDCLASSW {
                style: CS_DROPSHADOW,
                lpfnWndProc: Some(proc),
                hInstance: hinst.into(),
                lpszClassName: w!("connmgr_af_popup"),
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                ..Default::default()
            };
            RegisterClassW(&wc);
        });
    }

    /// Смена темы: кисть фона listbox пересоздастся с новым цветом
    pub fn reset_ctl_brush() {
        let old = CTL_BRUSH.swap(0, Ordering::Relaxed);
        if old != 0 {
            unsafe {
                let _ = DeleteObject(HBRUSH(old as _).into());
            }
        }
    }

    /// Уничтожить текущий список; вызывать в главном потоке.
    pub unsafe fn close_sync() {
        if let Some(p) = POPUP.lock().unwrap().take() {
            let _ = DestroyWindow(HWND(p.hwnd as _));
        }
    }

    /// Спрятать список из любого потока: уничтожение — в главном (поток создания окна).
    pub fn close() {
        let job = POPUP.lock().unwrap().as_ref().map(|p| p.app.clone());
        if let Some(a) = job {
            let _ = a.run_on_main_thread(|| unsafe { close_sync() });
        }
    }

    fn font(height: i32, weight: i32) -> HFONT {
        unsafe {
            CreateFontW(
                -height, 0, 0, 0, weight, 0, 0, 0, DEFAULT_CHARSET, FONT_OUTPUT_PRECISION(0), FONT_CLIP_PRECISION(0), CLEARTYPE_QUALITY, 0, w!("Segoe UI"),
            )
        }
    }

    /// Показать список записей у поля страницы (rect в CSS-пикселях страницы, dpr — её масштаб).
    pub fn show(app: &AppHandle, host: &str, cands: &[Cand], rect: &Rect, dpr: f64) {
        let a = app.clone();
        let host = host.to_string();
        let ids: Vec<String> = cands.iter().map(|c| c.id.clone()).collect();
        let rows: Vec<(String, String)> = cands.iter().map(|c| (c.name.clone(), c.user.clone())).collect();
        let (rx, ry, rw) = (rect.x, rect.y, rect.w);
        let n = cands.len();
        let _ = app.run_on_main_thread(move || {
            let Some(wv) = a.get_webview(crate::web::WEB) else { return };
            // HWND не Send: всё создание окна — внутри with_webview (главный поток)
            let _ = wv.with_webview(move |pw| unsafe {
                close_sync();
                let mut wh = HWND::default();
                if pw.controller().ParentWindow(&mut wh).is_err() || wh.0.is_null() {
                    return;
                }
                let scale = dpr.clamp(0.5, 4.0);
                let sc = (scale * 100.0) as u32;
                SCALE.store(sc, Ordering::Relaxed);
                ROW_H.store(px(42), Ordering::Relaxed);
                HEADER_H.store(px(26), Ordering::Relaxed);
                HOT.store(-1, Ordering::Relaxed);
                *ROWS.lock().unwrap() = rows;
                {
                    let mut f = FONTS.lock().unwrap();
                    for old in [f.0, f.1, f.2] {
                        if old != 0 {
                            let _ = DeleteObject(HFONT(old as _).into());
                        }
                    }
                    *f = (font(px(13), 600).0 as isize, font(px(11), 400).0 as isize, font(px(10), 600).0 as isize);
                }
                let w = (rw.max(260.0) * scale) as i32;
                let h = HEADER_H.load(Ordering::Relaxed) + n.min(6) as i32 * ROW_H.load(Ordering::Relaxed) + px(6);
                let mut pt = POINT { x: (rx * scale) as i32, y: (ry * scale) as i32 + 2 };
                let _ = ClientToScreen(wh, &mut pt);
                register();
                let hinst = GetModuleHandleW(None).unwrap_or_default();
                let Ok(popup) = CreateWindowExW(
                    WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    w!("connmgr_af_popup"),
                    w!(""),
                    WS_POPUP,
                    pt.x,
                    pt.y,
                    w,
                    h,
                    None,
                    None,
                    Some(hinst.into()),
                    None,
                ) else {
                    return;
                };
                let hh = HEADER_H.load(Ordering::Relaxed);
                let Ok(lb) = CreateWindowExW(
                    Default::default(),
                    w!("LISTBOX"),
                    w!(""),
                    WS_CHILD | WS_VISIBLE | WS_VSCROLL | WINDOW_STYLE(LBS_NOTIFY as u32) | WINDOW_STYLE(LBS_NOINTEGRALHEIGHT as u32)
                        | WINDOW_STYLE(LBS_OWNERDRAWFIXED as u32),
                    1,
                    hh,
                    w - 2,
                    h - hh - 1,
                    Some(popup),
                    None,
                    Some(hinst.into()),
                    None,
                ) else {
                    let _ = DestroyWindow(popup);
                    return;
                };
                let orig = SetWindowLongPtrW(lb, GWLP_WNDPROC, lb_proc as *const () as isize);
                *ORIG_LB.lock().unwrap() = Some(orig);
                for i in 0..n {
                    let _ = SendMessageW(lb, LB_ADDSTRING, None, Some(LPARAM(i as isize)));
                }
                let rgn = CreateRoundRectRgn(0, 0, w + 1, h + 1, px(10), px(10));
                let _ = SetWindowRgn(popup, Some(rgn), true);
                *POPUP.lock().unwrap() = Some(Popup { hwnd: popup.0 as isize, ids, host, app: a.clone() });
                let _ = ShowWindow(popup, SW_SHOWNOACTIVATE);
                let _ = SetWindowPos(popup, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                crate::web::diag(format!("af-popup hwnd={} n={} at={},{} w={}", popup.0 as isize, n, pt.x, pt.y, w));
            });
        });
    }
}

/// Спрятать список (фокус ушёл со страницы, скролл, Esc, смена вкладки/размера).
pub fn close_popup(app: &AppHandle) {
    #[cfg(windows)]
    {
        let _ = app;
        popup::close();
    }
    #[cfg(not(windows))]
    let _ = app;
}

#[cfg(windows)]
fn show_popup(app: &AppHandle, host: &str, cands: &[Cand], rect: &Rect, dpr: f64) {
    popup::show(app, host, cands, rect, dpr);
}

#[cfg(not(windows))]
fn show_popup(_app: &AppHandle, _host: &str, _cands: &[Cand], _rect: &Rect, _dpr: f64) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_matching() {
        assert_eq!(page_host("https://Git.Example.com:8443/login").as_deref(), Some("git.example.com"));
        assert_eq!(page_host("http://www.router.local/").as_deref(), Some("router.local"));
        assert_eq!(page_host("ftp://x/"), None);
        assert_eq!(uri_host("https://www.git.example.com:8443/"), uri_host("https://git.example.com/"));
        assert_eq!(uri_host("git.example.com").as_deref(), Some("git.example.com"));
        assert_eq!(uri_host("rdp://git.example.com"), None);
        assert_eq!(uri_host("ssh://host:22"), None);
        assert_ne!(uri_host("https://sub.git.example.com"), uri_host("https://git.example.com"));
        assert_eq!(uri_host("http://192.168.88.1/webfig"), uri_host("https://192.168.88.1/"));
    }

    #[test]
    fn item_matching() {
        let u = |s: &str| vec![s.to_string()];
        assert!(item_matches(1, &u("https://git.example.com/"), "git.example.com"));
        assert!(item_matches(1, &u("http://www.router.local:8080/"), "router.local"));
        assert!(!item_matches(2, &u("https://git.example.com/"), "git.example.com"));
        assert!(!item_matches(1, &u("rdp://git.example.com"), "git.example.com"));
        assert!(!item_matches(1, &u("https://sub.git.example.com/"), "git.example.com"));
        assert!(!item_matches(1, &u("https://git.example.com/"), "evil.example.com"));
        assert!(item_matches(1, &u("git.example.com"), "git.example.com"));
    }
}
