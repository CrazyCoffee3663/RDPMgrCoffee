//! Веб-вкладки: встроенная страница (веб-интерфейс роутера, камеры, панели управления).
//!
//! Страница живёт в ОДНОМ предсозданном дочернем WebView (`web-view`) поверх области
//! активной веб-вкладки главного окна. Контроллер создаётся ПРИ СТАРТЕ (пока браузерный
//! процесс простаивает): позднее создание контроллера на «живом» приложении зависает
//! (дамп: main в win32u/EmbeddedBrowserWebView/combase ожидании создания контроллера).
//! При открытии/переключении вкладки выполняется только navigate+place+show.
//!
//! ВАЖНО (Windows): web-view переиспользует environment главного webview (`with_environment`):
//! второе собственное окружение WebView2 в release не отрисовывается (белая область).
//! HWND web-view поднимается над main-webview (SetWindowPos HWND_TOP), иначе страница под интерфейсом.
//!
//! Безопасность: страница чужая, поэтому
//!  * у web-view нет прав на команды программы (capabilities выданы только webview «main»
//!    и окнам инструментов);
//!  * переходы только на http/https и никогда на адреса самой программы (tauri.localhost,
//!    ipc.localhost, сервер разработки);
//!  * новые окна (window.open, target=_blank) открываются в этом же web-view.

use tauri::webview::{NewWindowResponse, PageLoadEvent};
use tauri::{AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, Url, WebviewBuilder, WebviewUrl};

#[cfg(windows)]
use webview2_com::Microsoft::Web::WebView2::Win32::{
    ICoreWebView2Environment, ICoreWebView2_14, COREWEBVIEW2_SERVER_CERTIFICATE_ERROR_ACTION_ALWAYS_ALLOW,
    COREWEBVIEW2_SERVER_CERTIFICATE_ERROR_ACTION_DEFAULT,
};
#[cfg(windows)]
use webview2_com::ServerCertificateErrorDetectedEventHandler;
#[cfg(windows)]
use windows::core::Interface;
#[cfg(windows)]
use windows::Win32::Foundation::HWND;
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::{SetWindowPos, HWND_TOP, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE};

/// Единственный web-view для всех веб-вкладок (видна только активная).
pub const WEB: &str = "web-view";

/// Политика сертификатов: глобальный флаг настроек и список хостов-исключений
/// («только для проверенных источников»); решение принимается по URI конкретной страницы.
static CERT_GLOBAL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static CERT_HOSTS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

pub fn set_cert_policy(global: bool, hosts: Vec<String>) {
    CERT_GLOBAL.store(global, std::sync::atomic::Ordering::SeqCst);
    *CERT_HOSTS.lock().unwrap() = hosts;
}

/// Невалидный сертификат разрешён для адреса: глобальный флаг или хост в исключениях.
pub(crate) fn cert_allowed(global: bool, hosts: &[String], uri: &str) -> bool {
    if global {
        return true;
    }
    let Some(p) = crate::conn::parse_uri(uri.trim()) else { return false };
    if !matches!(p.scheme.as_str(), "http" | "https") {
        return false;
    }
    let h = p.host.trim().to_ascii_lowercase();
    let h = h.trim_end_matches('.');
    hosts.iter().any(|x| x == h)
}

// WebView2-объекты agile (free-threaded); обёртка позволяет хранить environment в state.
#[cfg(windows)]
struct EnvWrap(ICoreWebView2Environment);
#[cfg(windows)]
unsafe impl Send for EnvWrap {}
#[cfg(windows)]
unsafe impl Sync for EnvWrap {}

/// Диагностика веб-вкладок в %LOCALAPPDATA%\RDPMgrCoffee\web-diag.log.
pub(crate) fn diag(s: String) {
    if let Ok(base) = std::env::var("LOCALAPPDATA") {
        let dir = format!("{}\\RDPMgrCoffee", base);
        let _ = std::fs::create_dir_all(&dir);
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(format!("{}\\web-diag.log", dir)) {
            use std::io::Write;
            let _ = writeln!(f, "{}", s);
        }
    }
}

/// Поднять HWND web-view над main-webview.
#[cfg(windows)]
fn bring_to_front(app: &AppHandle) {
    let Some(wv) = app.get_webview(WEB) else { return };
    let _ = wv.with_webview(|pw| unsafe {
        let mut h = HWND::default();
        if pw.controller().ParentWindow(&mut h).is_ok() {
            let _ = SetWindowPos(h, Some(HWND_TOP), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
    });
}

#[cfg(not(windows))]
fn bring_to_front(_app: &AppHandle) {}

/// Environment главного webview (захват через main-поток, ждём ответ каналом).
#[cfg(windows)]
fn main_env(app: &AppHandle) -> Option<EnvWrap> {
    let (tx, rx) = std::sync::mpsc::channel();
    if let Some(mw) = app.get_webview("main") {
        let _ = mw.with_webview(move |pw| {
            let _ = tx.send(EnvWrap(pw.environment()));
        });
    }
    let got = rx.recv_timeout(std::time::Duration::from_secs(3)).ok();
    diag(format!("main_env captured={}", got.is_some()));
    got
}

fn allowed(u: &Url) -> bool {
    if !matches!(u.scheme(), "http" | "https") {
        return false;
    }
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    if host == "tauri.localhost" || host == "ipc.localhost" || host.ends_with(".tauri.localhost") {
        return false;
    }
    // Сервер разработки интерфейса: на dev-порту блокируется весь loopback-диапазон
    if cfg!(debug_assertions) && u.port() == Some(1420) {
        let h = host.trim_end_matches('.');
        let v6 = h.trim_matches(['[', ']']).parse::<std::net::Ipv6Addr>().ok();
        let loopback = h == "localhost"
            || h.ends_with(".localhost")
            || h.parse::<std::net::Ipv4Addr>().map(|ip| ip.is_loopback() || ip.is_unspecified()).unwrap_or(false)
            || v6.map(|ip| ip.is_loopback() || ip.is_unspecified() || ip.to_ipv4_mapped().map(|v4| v4.is_loopback()).unwrap_or(false)).unwrap_or(false);
        if loopback {
            return false;
        }
    }
    true
}

fn check_label(label: &str) -> Result<(), String> {
    if label.starts_with("web-") && label.len() < 64 && label[4..].chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        Ok(())
    } else {
        Err("Неверный идентификатор веб-вкладки".into())
    }
}

#[derive(Clone, serde::Serialize)]
struct NavEvent {
    label: String,
    url: String,
    loading: bool,
}

/// Создать предсозданный скрытый web-view (при старте и как fallback в open).
fn ensure_web(app: &AppHandle) {
    if app.get_webview(WEB).is_some() {
        return;
    }
    let Some(win) = app.get_window("main") else { return };
    let (a1, a2) = (app.clone(), app.clone());
    let mut builder = WebviewBuilder::new(WEB, WebviewUrl::External("about:blank".parse().unwrap()))
        .on_navigation(allowed)
        .on_new_window(move |u, _| {
            if allowed(&u) {
                if let Some(wv) = a1.get_webview(WEB) {
                    let _ = wv.navigate(u);
                }
            }
            NewWindowResponse::Deny
        })
        .on_page_load(move |wv, p| {
            let _ = a2.emit(
                "web-nav",
                NavEvent { label: WEB.to_string(), url: p.url().to_string(), loading: matches!(p.event(), PageLoadEvent::Started) },
            );
            diag(format!("pageload started={} url={}", matches!(p.event(), PageLoadEvent::Started), p.url()));
            if matches!(p.event(), PageLoadEvent::Started) {
                crate::autofill::forget(&a2);
            }
            if matches!(p.event(), PageLoadEvent::Finished) {
                bring_to_front(&a2);
                // Страховка: если при создании контроллер ещё не был готов, хуки не повесились
                crate::autofill::hook(&a2);
                hook_cert(&a2);
            }
            let _ = wv;
        })
        .disable_drag_drop_handler()
        .initialization_script(crate::autofill::script());
    #[cfg(windows)]
    if let Some(env) = main_env(app) {
        builder = builder.with_environment(env.0);
    }
    diag("ensure_web create begin".into());
    match win.add_child(builder, LogicalPosition::new(0.0, 0.0), LogicalSize::new(1.0, 1.0)) {
        Ok(_) => {
            diag("ensure_web create ok".into());
            crate::autofill::hook(app);
            hook_cert(app);
            if let Some(wv) = app.get_webview(WEB) {
                let _ = wv.hide();
            }
        }
        Err(e) => diag(format!("ensure_web create ERR {}", e)),
    }
}

/// Предсоздание web-view при старте приложения (пока браузерный процесс простаивает).
pub fn init(app: &AppHandle) {
    let a = app.clone();
    let _ = app.run_on_main_thread(move || ensure_web(&a));
}

/// Открыть/переключить страницу активной веб-вкладки: только navigate+place+show.
pub fn open(app: &AppHandle, label: String, url: String, x: f64, y: f64, w: f64, h: f64, unsafe_tls: bool) -> Result<(), String> {
    check_label(&label)?;
    let u = Url::parse(url.trim()).map_err(|_| "Неверный адрес страницы".to_string())?;
    if !allowed(&u) {
        return Err("Открывать можно только адреса http:// и https://".into());
    }
    let url_dbg = u.to_string();
    let a = app.clone();
    let _ = app.run_on_main_thread(move || {
        ensure_web(&a);
        let Some(wv) = a.get_webview(WEB) else {
            diag("open no web-view".into());
            return;
        };
        diag(format!("open label={} url={}", label, url_dbg));
        let _ = wv.navigate(u);
        let _ = wv.set_position(LogicalPosition::new(x, y));
        let _ = wv.set_size(LogicalSize::new(w.max(1.0), h.max(1.0)));
        let locked = *a.state::<crate::rdp::Rdp>().locked.lock().unwrap();
        let _ = if locked { wv.hide() } else { wv.show() };
        bring_to_front(&a);
        CERT_GLOBAL.store(unsafe_tls, std::sync::atomic::Ordering::SeqCst);
    });
    Ok(())
}

/// Обработчик ошибок сертификата (WebView2 ServerCertificateErrorDetected): решение по URI
/// страницы — глобальный флаг настроек или хост в списке исключений, иначе штатное предупреждение.
#[cfg(windows)]
fn hook_cert(app: &AppHandle) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static HOOKED: AtomicBool = AtomicBool::new(false);
    if HOOKED.swap(true, Ordering::SeqCst) {
        return;
    }
    let Some(wv) = app.get_webview(WEB) else { return };
    let _ = wv.with_webview(|pw| unsafe {
        let Ok(w) = pw.controller().CoreWebView2() else {
            HOOKED.store(false, Ordering::SeqCst);
            return;
        };
        let Ok(w14) = w.cast::<ICoreWebView2_14>() else {
            HOOKED.store(false, Ordering::SeqCst);
            return;
        };
        let mut token = 0i64;
        let _ = w14.add_ServerCertificateErrorDetected(
            &ServerCertificateErrorDetectedEventHandler::create(Box::new(|_s, args| {
                if let Some(a) = args {
                    let mut raw = windows::core::PWSTR::null();
                    let uri = if a.RequestUri(&mut raw).is_ok() { webview2_com::take_pwstr(raw) } else { String::new() };
                    let hosts = CERT_HOSTS.lock().unwrap().clone();
                    let allow = cert_allowed(CERT_GLOBAL.load(Ordering::SeqCst), &hosts, &uri);
                    diag(format!("cert uri={} allow={}", uri, allow));
                    let _ = a.SetAction(if allow {
                        COREWEBVIEW2_SERVER_CERTIFICATE_ERROR_ACTION_ALWAYS_ALLOW
                    } else {
                        COREWEBVIEW2_SERVER_CERTIFICATE_ERROR_ACTION_DEFAULT
                    });
                }
                Ok(())
            })),
            &mut token,
        );
    });
}

#[cfg(not(windows))]
fn hook_cert(_app: &AppHandle) {}

pub fn place(app: &AppHandle, label: &str, x: f64, y: f64, w: f64, h: f64, visible: bool) -> Result<(), String> {
    check_label(label)?;
    crate::autofill::close_popup(app);
    let locked = *app.state::<crate::rdp::Rdp>().locked.lock().unwrap();
    let Some(wv) = app.get_webview(WEB) else { return Ok(()) };
    let _ = wv.set_position(LogicalPosition::new(x, y));
    let _ = wv.set_size(LogicalSize::new(w.max(1.0), h.max(1.0)));
    let _ = if visible && !locked { wv.show() } else { wv.hide() };
    diag(format!("place label={} visible={} locked={} rect={},{},{},{}", label, visible, locked, x, y, w, h));
    if visible && !locked {
        bring_to_front(app);
    }
    Ok(())
}

pub fn close(app: &AppHandle, label: &str) {
    if check_label(label).is_ok() {
        if let Some(wv) = app.get_webview(WEB) {
            let _ = wv.hide();
        }
    }
}

/// Выдать фокус странице.
pub fn focus(app: &AppHandle, label: &str) -> Result<(), String> {
    check_label(label)?;
    let wv = app.get_webview(WEB).ok_or("Страница закрыта")?;
    wv.set_focus().map_err(|e| e.to_string())
}

/// back | forward | reload | stop
pub fn nav(app: &AppHandle, label: &str, op: &str) -> Result<(), String> {
    check_label(label)?;
    let wv = app.get_webview(WEB).ok_or("Страница закрыта")?;
    match op {
        "back" => wv.eval("history.back()"),
        "forward" => wv.eval("history.forward()"),
        "reload" => wv.reload(),
        "stop" => wv.eval("window.stop()"),
        _ => return Err("Неизвестное действие".into()),
    }
    .map_err(|e| e.to_string())
}

/// Блокировка хранилища: спрятать web-view.
pub fn hide_all(app: &AppHandle) {
    crate::autofill::close_popup(app);
    if let Some(wv) = app.get_webview(WEB) {
        let _ = wv.hide();
    }
}

/// Разблокировка: показать web-view (видимость уточнит place()).
pub fn show_all(app: &AppHandle) {
    if let Some(wv) = app.get_webview(WEB) {
        let _ = wv.show();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navigation_filter() {
        let ok = |s: &str| allowed(&Url::parse(s).unwrap());
        assert!(ok("https://192.168.88.1/webfig/"));
        assert!(ok("http://router.local"));
        assert!(!ok("http://tauri.localhost/"));
        assert!(!ok("https://ipc.localhost/plugin:opener|open_url"));
        assert!(!ok("file:///C:/Windows/win.ini"));
        assert!(!ok("javascript:alert(1)"));
        assert!(!ok("tauri://localhost"));
        assert!(check_label("web-abc-1").is_ok());
        assert!(check_label("main").is_err());
    }

    /// v61/v79д: dev-фильтр закрывает весь loopback на порту 1420, внешние адреса — нет
    #[test]
    fn dev_filter_covers_loopback_forms() {
        let ok = |s: &str| allowed(&Url::parse(s).unwrap());
        if cfg!(debug_assertions) {
            assert!(!ok("http://localhost:1420/"));
            assert!(!ok("http://127.0.0.1:1420/"));
            assert!(!ok("http://[::1]:1420/"));
            assert!(!ok("http://localhost.:1420/"));
            assert!(!ok("http://127.0.0.2:1420/"));
            assert!(!ok("http://127.1:1420/"));
            assert!(!ok("http://2130706433:1420/"));
            assert!(!ok("http://sub.localhost:1420/"));
            assert!(!ok("http://0.0.0.0:1420/"));
            assert!(!ok("http://[::]:1420/"));
            assert!(!ok("http://[::ffff:127.0.0.1]:1420/"));
            assert!(ok("http://localhost:8080/"));
            assert!(ok("http://192.168.1.1:1420/"));
            assert!(ok("https://example.com:1420/"));
        }
    }
}
