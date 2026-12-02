//! Веб-вкладки: встроенная страница (веб-интерфейс роутера, камеры, панели управления)
//! — отдельный WebView поверх области вкладки главного окна.
//!
//! ВАЖНО (Windows): все веб-вкладки обязаны переиспользовать environment главного webview
//! (`with_environment`). Второе собственное окружение WebView2 в release-сборке создаёт
//! контроллер, который навигацию проходит, но НЕ отрисовывается (белая область).
//! Подтверждено пробой webprobe: общий environment рисуется, отдельный — белый.
//!
//! Безопасность: страница чужая, поэтому
//!  * у веб-вкладок нет прав на команды программы (capabilities выданы только webview «main»
//!    и окнам инструментов, а не всему окну);
//!  * переходы только на http/https и никогда на адреса самой программы (tauri.localhost,
//!    ipc.localhost, сервер разработки) — иначе страница могла бы загрузить интерфейс программы;
//!  * новые окна (window.open, target=_blank) открываются в этой же вкладке.

use tauri::webview::{NewWindowResponse, PageLoadEvent};
use tauri::{AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, Url, WebviewBuilder, WebviewUrl};

#[cfg(windows)]
use webview2_com::Microsoft::Web::WebView2::Win32::{
    ICoreWebView2Environment, ICoreWebView2_14, COREWEBVIEW2_SERVER_CERTIFICATE_ERROR_ACTION_ALWAYS_ALLOW,
};
#[cfg(windows)]
use webview2_com::ServerCertificateErrorDetectedEventHandler;
#[cfg(windows)]
use windows::core::Interface;
#[cfg(windows)]
use windows::Win32::Foundation::HWND;
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::{SetWindowPos, HWND_TOP, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE};

// WebView2-объекты agile (free-threaded); обёртка позволяет хранить environment в state.
#[cfg(windows)]
struct EnvWrap(ICoreWebView2Environment);
#[cfg(windows)]
unsafe impl Send for EnvWrap {}
#[cfg(windows)]
unsafe impl Sync for EnvWrap {}

/// Диагностика веб-вкладок в %LOCALAPPDATA%\RDPMgrCoffee\web-diag.log (для разбора пустых вкладок).
fn diag(s: String) {
    if let Ok(base) = std::env::var("LOCALAPPDATA") {
        let dir = format!("{}\\RDPMgrCoffee", base);
        let _ = std::fs::create_dir_all(&dir);
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(format!("{}\\web-diag.log", dir)) {
            use std::io::Write;
            let _ = writeln!(f, "{}", s);
        }
    }
}

/// Поднять HWND вкладки над main-webview (иначе страница может оказаться под интерфейсом).
#[cfg(windows)]
fn bring_to_front(app: &AppHandle, label: &str) {
    let Some(wv) = app.get_webview(label) else { return };
    let _ = wv.with_webview(|pw| unsafe {
        let mut h = HWND::default();
        if pw.controller().ParentWindow(&mut h).is_ok() {
            let _ = SetWindowPos(h, Some(HWND_TOP), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
            diag(format!("bring_to_front hwnd={}", h.0 as isize));
        }
    });
}

#[cfg(not(windows))]
fn bring_to_front(_app: &AppHandle, _label: &str) {}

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
    // Сервер разработки интерфейса: на dev-порту блокируется весь loopback-диапазон,
    // а не два написания — [::1], localhost. и 127.0.0.2 раньше проходили фильтр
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

/// Открыть страницу поверх области вкладки (логические пиксели окна).
/// `unsafe_tls` — принимать невалидные/self-signed сертификаты (галочка в настройках).
pub fn open(app: &AppHandle, label: String, url: String, x: f64, y: f64, w: f64, h: f64, unsafe_tls: bool) -> Result<(), String> {
    check_label(&label)?;
    let u = Url::parse(url.trim()).map_err(|_| "Неверный адрес страницы".to_string())?;
    if !allowed(&u) {
        return Err("Открывать можно только адреса http:// и https://".into());
    }
    if let Some(old) = app.get_webview(&label) {
        let _ = old.close();
    }
    let win = app.get_window("main").ok_or("Главное окно не найдено")?;
    let url_dbg = u.to_string();
    let (a1, a2, l1, l2) = (app.clone(), app.clone(), label.clone(), label.clone());
    let mut builder = WebviewBuilder::new(&label, WebviewUrl::External(u))
        .on_navigation(allowed)
        .on_new_window(move |u, _| {
            if allowed(&u) {
                if let Some(wv) = a1.get_webview(&l1) {
                    let _ = wv.navigate(u);
                }
            }
            NewWindowResponse::Deny
        })
        .on_page_load(move |wv, p| {
            let _ = a2.emit(
                "web-nav",
                NavEvent { label: l2.clone(), url: p.url().to_string(), loading: matches!(p.event(), PageLoadEvent::Started) },
            );
            diag(format!("pageload label={} started={} url={}", l2, matches!(p.event(), PageLoadEvent::Started), p.url()));
            if matches!(p.event(), PageLoadEvent::Finished) {
                bring_to_front(&a2, &l2);
            }
            let _ = wv;
        })
        .disable_drag_drop_handler();
    // Общий environment главного webview: отдельное окружение не отрисовывается (release).
    #[cfg(windows)]
    {
        let env = main_env(app);
        diag(format!("open label={} url={} env={}", label, url_dbg, env.is_some()));
        if let Some(env) = env {
            builder = builder.with_environment(env.0);
        }
    }
    #[cfg(not(windows))]
    diag(format!("open label={} url={}", label, url_dbg));
    // Создаём webview НА main-потоке (как в проверенной пробе): add_child с worker-потока
    // ждёт main через канал и может зависнуть, блокируя и команду, и интерфейс.
    let (win2, app3, label3) = (win.clone(), app.clone(), label.clone());
    let _ = app.run_on_main_thread(move || {
        diag(format!("add_child begin label={}", label3));
        match win2.add_child(builder, LogicalPosition::new(x, y), LogicalSize::new(w.max(1.0), h.max(1.0))) {
            Ok(_) => {
                diag(format!("add_child ok label={}", label3));
                bring_to_front(&app3, &label3);
                if unsafe_tls {
                    accept_invalid_certs(&app3, &label3);
                }
                // Хранилище могли заблокировать, пока страница открывалась:
                // новый webview сразу прячем — place() покажет его после разблокировки
                if *app3.state::<crate::rdp::Rdp>().locked.lock().unwrap() {
                    if let Some(wv) = app3.get_webview(&label3) {
                        let _ = wv.hide();
                    }
                }
            }
            Err(e) => diag(format!("add_child ERR label={} {}", label3, e)),
        }
    });
    Ok(())
}

/// Принимать невалидные сертификаты для вкладки (WebView2 ServerCertificateErrorDetected).
#[cfg(windows)]
fn accept_invalid_certs(app: &AppHandle, label: &str) {
    let Some(wv) = app.get_webview(label) else { return };
    let _ = wv.with_webview(|pw| unsafe {
        let Ok(w) = pw.controller().CoreWebView2() else { return };
        let Ok(w14) = w.cast::<ICoreWebView2_14>() else { return };
        let mut token = 0i64;
        let _ = w14.add_ServerCertificateErrorDetected(
            &ServerCertificateErrorDetectedEventHandler::create(Box::new(|_s, args| {
                if let Some(a) = args {
                    let _ = a.SetAction(COREWEBVIEW2_SERVER_CERTIFICATE_ERROR_ACTION_ALWAYS_ALLOW);
                }
                Ok(())
            })),
            &mut token,
        );
    });
}

#[cfg(not(windows))]
fn accept_invalid_certs(_app: &AppHandle, _label: &str) {}

pub fn place(app: &AppHandle, label: &str, x: f64, y: f64, w: f64, h: f64, visible: bool) -> Result<(), String> {
    check_label(label)?;
    let locked = *app.state::<crate::rdp::Rdp>().locked.lock().unwrap();
    let Some(wv) = app.get_webview(label) else { return Ok(()) };
    let _ = wv.set_position(LogicalPosition::new(x, y));
    let _ = wv.set_size(LogicalSize::new(w.max(1.0), h.max(1.0)));
    let _ = if visible && !locked { wv.show() } else { wv.hide() };
    diag(format!("place label={} visible={} locked={} rect={},{},{},{}", label, visible, locked, x, y, w, h));
    if visible && !locked {
        bring_to_front(app, label);
    }
    Ok(())
}

pub fn close(app: &AppHandle, label: &str) {
    if check_label(label).is_ok() {
        if let Some(wv) = app.get_webview(label) {
            let _ = wv.close();
        }
    }
}

/// Выдать фокус странице вкладки.
pub fn focus(app: &AppHandle, label: &str) -> Result<(), String> {
    check_label(label)?;
    let wv = app.get_webview(label).ok_or("Страница закрыта")?;
    wv.set_focus().map_err(|e| e.to_string())
}

/// back | forward | reload | stop
pub fn nav(app: &AppHandle, label: &str, op: &str) -> Result<(), String> {
    check_label(label)?;
    let wv = app.get_webview(label).ok_or("Страница закрыта")?;
    match op {
        "back" => wv.eval("history.back()"),
        "forward" => wv.eval("history.forward()"),
        "reload" => wv.reload(),
        "stop" => wv.eval("window.stop()"),
        _ => return Err("Неизвестное действие".into()),
    }
    .map_err(|e| e.to_string())
}

/// Блокировка хранилища: спрятать все веб-вкладки (интерфейс покажет их снова после разблокировки)
pub fn hide_all(app: &AppHandle) {
    for (label, wv) in app.webviews() {
        if label.starts_with("web-") {
            let _ = wv.hide();
        }
    }
}

/// Разблокировка: вернуть веб-вкладки (видимость конкретной вкладки уточнит place()).
pub fn show_all(app: &AppHandle) {
    for (label, wv) in app.webviews() {
        if label.starts_with("web-") {
            let _ = wv.show();
        }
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
        // В debug-сборке (cargo test) сервер разработки недоступен веб-вкладке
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
            // Другой порт и внешние адреса не затрагиваются
            assert!(ok("http://localhost:8080/"));
            assert!(ok("http://192.168.1.1:1420/"));
            assert!(ok("https://example.com:1420/"));
        }
    }
}
