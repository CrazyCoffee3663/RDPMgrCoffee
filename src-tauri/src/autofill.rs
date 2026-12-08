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
        use webview2_com::{take_pwstr, WebMessageReceivedEventHandler};
        use windows::core::PWSTR;
        let Some(wv) = app.get_webview(crate::web::WEB) else { return };
        let a = app.clone();
        let _ = wv.with_webview(move |pw| unsafe {
            let Ok(w) = pw.controller().CoreWebView2() else { return };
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

// ---------- Native-список поверх WebView (главный поток) ----------

#[cfg(windows)]
mod popup {
    use super::{fill, Cand, Rect};
    use std::sync::{Mutex, Once, OnceLock};
    use tauri::{AppHandle, Manager};
    use windows::core::w;
    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        CreateSolidBrush, ClientToScreen, GetStockObject, SetBkColor, SetTextColor, DEFAULT_GUI_FONT, HBRUSH, HDC,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, CreateWindowExW, DefWindowProcW, DestroyWindow, LoadCursorW, RegisterClassW, SendMessageW, SetWindowLongPtrW,
        SetWindowPos, ShowWindow, GWLP_WNDPROC, IDC_ARROW, LB_ADDSTRING, LB_GETCURSEL, LBN_SELCHANGE, LBS_NOINTEGRALHEIGHT, LBS_NOTIFY,
        MA_NOACTIVATE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, WINDOW_STYLE, WM_COMMAND, WM_CTLCOLORLISTBOX,
        WM_MOUSEACTIVATE, WM_SETFOCUS, WM_SETFONT, WNDCLASSW, WNDPROC, WS_CHILD, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
        WS_POPUP, WS_VISIBLE, WS_VSCROLL, HWND_TOPMOST,
    };

    struct Popup {
        hwnd: isize,
        ids: Vec<String>,
        host: String,
        app: AppHandle,
    }

    static POPUP: Mutex<Option<Popup>> = Mutex::new(None);
    static BRUSH: OnceLock<isize> = OnceLock::new();
    static ORIG_LB: Mutex<Option<isize>> = Mutex::new(None);

    // Listbox не должен забирать фокус: иначе при уничтожении списка фокус возвращается
    // в поле страницы, focusin открывает список заново и окно «не пропадает после выбора»
    unsafe extern "system" fn lb_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        match msg {
            WM_SETFOCUS => LRESULT(0),
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            _ => {
                let orig = ORIG_LB.lock().unwrap().unwrap_or(0);
                if orig == 0 {
                    return DefWindowProcW(hwnd, msg, wp, lp);
                }
                CallWindowProcW(std::mem::transmute::<isize, WNDPROC>(orig), hwnd, msg, wp, lp)
            }
        }
    }

    // Тёмная тема списка: фон #1b2430, текст #e6edf3 (COLORREF = 0x00BBGGRR)
    const BG: COLORREF = COLORREF(0x0030241b);
    const FG: COLORREF = COLORREF(0x00f3ede6);

    fn brush() -> HBRUSH {
        HBRUSH(*BRUSH.get_or_init(|| unsafe { CreateSolidBrush(BG).0 as isize }) as _)
    }

    unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        match msg {
            // Клик по списку не должен активировать окно (фокус остаётся в поле страницы),
            // но и не должен съеждаться: MA_NOACTIVATE пропускает сообщение в listbox
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_CTLCOLORLISTBOX => {
                let hdc = HDC(wp.0 as _);
                let _ = SetBkColor(hdc, BG);
                let _ = SetTextColor(hdc, FG);
                LRESULT(brush().0 as isize)
            }
            WM_COMMAND => {
                if ((wp.0 >> 16) & 0xffff) as u32 == LBN_SELCHANGE {
                    let lb = HWND(lp.0 as _);
                    let sel = SendMessageW(lb, LB_GETCURSEL, None, None).0;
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
                lpfnWndProc: Some(proc),
                hInstance: hinst.into(),
                lpszClassName: w!("connmgr_af_popup"),
                hbrBackground: brush(),
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                ..Default::default()
            };
            RegisterClassW(&wc);
        });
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

    /// Показать список записей у поля страницы (rect в CSS-пикселях страницы, dpr — её масштаб).
    pub fn show(app: &AppHandle, host: &str, cands: &[Cand], rect: &Rect, dpr: f64) {
        let a = app.clone();
        let host = host.to_string();
        let ids: Vec<String> = cands.iter().map(|c| c.id.clone()).collect();
        let rows: Vec<String> = cands
            .iter()
            .map(|c| if c.user.is_empty() { c.name.clone() } else { format!("{}  —  {}", c.name, c.user) })
            .collect();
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
                let w = (rw.max(240.0) * scale) as i32;
                let row = (18.0 * scale) as i32;
                let h = n.min(6) as i32 * row + 6;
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
                let Ok(lb) = CreateWindowExW(
                    Default::default(),
                    w!("LISTBOX"),
                    w!(""),
                    WS_CHILD | WS_VISIBLE | WS_VSCROLL | WINDOW_STYLE(LBS_NOTIFY as u32) | WINDOW_STYLE(LBS_NOINTEGRALHEIGHT as u32),
                    0,
                    0,
                    w,
                    h,
                    Some(popup),
                    None,
                    Some(hinst.into()),
                    None,
                ) else {
                    let _ = DestroyWindow(popup);
                    return;
                };
                let font = GetStockObject(DEFAULT_GUI_FONT);
                let _ = SendMessageW(lb, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
                let orig = SetWindowLongPtrW(lb, GWLP_WNDPROC, lb_proc as *const () as isize);
                *ORIG_LB.lock().unwrap() = Some(orig);
                for r in &rows {
                    let s = windows::core::HSTRING::from(r.as_str());
                    let _ = SendMessageW(lb, LB_ADDSTRING, None, Some(LPARAM(s.as_ptr() as isize)));
                }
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
