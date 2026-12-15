//! RDP во вкладке: создаём окно-хост поверх области вкладки и встраиваем в него
//! FreeRDP (/parent-window). Параметры, включая пароль, передаются через stdin.
//!
//! Хост — отдельное окно без рамки, принадлежащее главному (owned popup), а не дочернее:
//! WebView2 рисует через DirectComposition поверх всех дочерних окон, поэтому дочернее
//! окно оказывалось под страницей и сеанс не было видно.

use crate::conn::ConnParams;
use crate::sessions::emit_status;
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tauri::{AppHandle, Manager};

pub static FREERDP_EXE: OnceLock<PathBuf> = OnceLock::new();

/// VK_LWIN, VK_RWIN, VK_LCONTROL, VK_RCONTROL, VK_LMENU, VK_RMENU, VK_LSHIFT, VK_RSHIFT.
/// При Win+L их отпускание происходит на рабочем столе Winlogon: LL-хук FreeRDP его
/// не видит, и сервер продолжает считать клавишу зажатой (залипание Win).
const MODIFIER_VKS: [u16; 8] = [0x5B, 0x5C, 0xA2, 0xA3, 0xA4, 0xA5, 0xA0, 0xA1];

/// Отпускаем только не зажатые физически модификаторы: иначе собьём реальный ввод.
fn unheld_modifiers(pressed: impl Fn(u16) -> bool) -> Vec<u16> {
    MODIFIER_VKS.iter().copied().filter(|vk| !pressed(*vk)).collect()
}

/// Разрешение сеанса и режим масштабирования.
/// ""/auto/dynamic — разрешение следует за окном (как mstsc, нравится пользователю);
/// промежуточные «минимальные» размеры при восстановлении/разворачивании гасятся
/// задержкой win::resize_delay, иначе сервер перестраивает окна в левый верхний угол.
/// scale — разрешение вкладки + /smart-sizing: картинка вписывается с сохранением
/// пропорций (fit_rect), разрешение стола не меняется.
fn resolution_args(mode: &str, w: i32, h: i32, legacy: bool) -> Result<Vec<String>, String> {
    let mut a = Vec::new();
    match mode {
        "" | "auto" | "dynamic" => {
            a.push(format!("/size:{}x{}", w.max(640), h.max(480)));
            if legacy {
                // Старый сервер (устаревший TLS) — как правило RDP до 7.0: канала disp нет,
                // /dynamic-resolution там молча не работает. Масштабируем картинку под окно.
                a.push("/smart-sizing".into());
            } else {
                a.push("/dynamic-resolution".into());
            }
        }
        "scale" => {
            a.push(format!("/size:{}x{}", w.max(640), h.max(480)));
            a.push("/smart-sizing".into());
        }
        r => {
            // Только ШИРИНАxВЫСОТА: свободная строка ушла бы в /size как есть и могла
            // содержать перевод строки с чужим ключом
            let valid = r.split_once('x').is_some_and(|(rw, rh)| {
                !rw.is_empty() && !rh.is_empty() && rw.bytes().all(|b| b.is_ascii_digit()) && rh.bytes().all(|b| b.is_ascii_digit())
            });
            if !valid {
                return Err(format!("Неверное разрешение «{}»: ожидается ШИРИНАxВЫСОТА, например 1280x720", r));
            }
            a.push(format!("/size:{}", r));
            a.push("/smart-sizing".into());
        }
    }
    Ok(a)
}

/// Вписать прямоугольник sw×sh в tw×th с сохранением пропорций, по центру.
/// FreeRDP /smart-sizing растягивает картинку без пропорций — пропорции держим
/// размером самого окна сеанса, поля даёт чёрный фон хоста.
fn fit_rect(tw: i32, th: i32, sw: i32, sh: i32) -> (i32, i32, i32, i32) {
    let (w, h) = if (tw as i64) * (sh as i64) < (th as i64) * (sw as i64) {
        (tw, (tw as i64 * sh as i64 / sw as i64) as i32)
    } else {
        ((th as i64 * sw as i64 / sh as i64) as i32, th)
    };
    let w = w.max(1);
    let h = h.max(1);
    ((tw - w) / 2, (th - h) / 2, w, h)
}

/// Задержка перед отправкой нового размера FreeRDP. Рост — после устаканивания (300 мс);
/// уменьшение — только если малый размер держится 1.5 с: промежуточный минимальный размер
/// при восстановлении свёрнутого окна не должен уйти на сервер (окна там сжимаются в угол).
/// Для /smart-sizing задержка обычная: масштаб промежуточного размера безвреден.
fn resize_delay(scale: bool, w: i32, h: i32, last: Option<(i32, i32)>) -> u32 {
    if scale {
        return 200;
    }
    match last {
        Some((lw, lh)) if (w as i64) * (h as i64) < (lw as i64) * (lh as i64) => 1500,
        _ => 300,
    }
}

struct RdpSession {
    hwnd: isize,
    child: Arc<Mutex<Child>>,
    pid: u32,
    /// Объект задания Windows с процессом FreeRDP: через него включается/выключается
    /// доступ к буферу обмена, а при закрытии программы FreeRDP завершается вместе с ней
    job: isize,
    /// Буфер обмена для этого подключения разрешён в настройках записи
    clip: bool,
    /// Сейчас доступ к буферу открыт
    clip_on: bool,
    /// Вкладка активна: критерий изоляции буфера. Диалоги и сворачивание прячут окно
    /// сеанса, но не должны отрезать буфер сеанса, в котором работают
    active: bool,
    /// Последнее положение в клиентских координатах главного окна и видимость
    rect: (i32, i32, i32, i32, bool),
    /// Сеанс открыт в отдельном окне (не следует за вкладкой)
    detached: bool,
}

/// Для оконной процедуры хоста: доступ к состоянию приложения
static APP: OnceLock<AppHandle> = OnceLock::new();

#[derive(Default)]
pub struct Rdp {
    sessions: Mutex<HashMap<u32, RdpSession>>,
    /// Хранилище заблокировано: окна сеансов скрыты, буфер обмена закрыт
    pub locked: Mutex<bool>,
}

#[cfg(windows)]
mod win {
    use std::collections::HashMap;
    use std::sync::{LazyLock, Mutex};
    use windows::core::w;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::Graphics::Gdi::{GetStockObject, BLACK_BRUSH, HBRUSH};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::*;

    extern "system" fn host_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        unsafe {
            if msg == WM_SIZE {
                // Окно FreeRDP всегда занимает всю область вкладки
                let w = (lp.0 & 0xffff) as i32;
                let h = ((lp.0 >> 16) & 0xffff) as i32;
                if let Ok(child) = GetWindow(hwnd, GW_CHILD) {
                    let (x, y, fw, fh) = child_rect(hwnd, w, h);
                    move_async(child, x, y, fw, fh, false);
                }
                // Когда размер устоится — ещё раз сообщить FreeRDP, иначе он
                // пропускает частые изменения и разрешение сервера не обновляется.
                // Уменьшение держим 1.5 с: промежуточный малый размер не уходит на сервер.
                let scale = ASPECT.lock().unwrap().contains_key(&(hwnd.0 as isize));
                let last = LAST_SIZE.lock().unwrap().get(&(hwnd.0 as isize)).copied();
                SetTimer(Some(hwnd), RESIZE_TIMER, super::resize_delay(scale, w, h, last), None);
            }
            // Системный фокус остаётся на хосте: LL-хук FreeRDP пересылает клавиши
            // только когда hwndFocus потока foreground равен окну /parent-window.
            // Окну FreeRDP о фокусе сообщаем письмом: без WM_SETFOCUS оно держит
            // ввод приостановленным (SuspendInput) и не шлёт мышь.
            if msg == WM_SETFOCUS {
                if let Ok(child) = GetWindow(hwnd, GW_CHILD) {
                    let _ = PostMessageW(Some(child), WM_SETFOCUS, WPARAM(0), LPARAM(0));
                    FOCUS_NOTIFIED.lock().unwrap().insert(hwnd.0 as isize, child.0 as isize);
                }
                // Фокус вернулся (вкладка, разблокировка, возврат после Win+L) —
                // отпускаем модификаторы, отпускание которых хук пропустил.
                // С задержкой: FreeRDP снимает SuspendInput лишь обработав свой
                // WM_SETFOCUS (письмо), до этого input_skip глотает события.
                std::thread::spawn(|| {
                    std::thread::sleep(std::time::Duration::from_millis(250));
                    release_stuck_modifiers("setfocus");
                });
                return LRESULT(0);
            }
            // Разблокировка ПК: фокус ещё может не вернуться к хосту — отпускаем с задержкой
            if msg == WM_WTSSESSION_CHANGE && wp.0 == WTS_SESSION_UNLOCK as usize {
                std::thread::spawn(|| {
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    release_stuck_modifiers("unlock");
                });
                return LRESULT(0);
            }
            if msg == WM_DESTROY {
                let _ = windows::Win32::System::RemoteDesktop::WTSUnRegisterSessionNotification(hwnd);
            }
            // Щелчок по окну FreeRDP уводит фокус в его процесс — хук тогда глотает
            // клавиатуру. Возвращаем фокус хосту, а сеансу снова сообщаем о фокусе.
            // Фокус ушёл в другой контрол приложения или другую программу — глушим ввод сеанса.
            if msg == WM_KILLFOCUS {
                if let Ok(child) = GetWindow(hwnd, GW_CHILD) {
                    if HWND(wp.0 as _) == child {
                        // SetFocus шлёт WM_KILLFOCUS в поток сеанса синхронно — не блокируемся, если он завис
                        if alive(child) {
                            let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(Some(hwnd));
                        }
                        let _ = PostMessageW(Some(child), WM_SETFOCUS, WPARAM(0), LPARAM(0));
                        FOCUS_NOTIFIED.lock().unwrap().insert(hwnd.0 as isize, child.0 as isize);
                    } else {
                        let _ = PostMessageW(Some(child), WM_KILLFOCUS, WPARAM(0), LPARAM(0));
                    }
                }
                return LRESULT(0);
            }
            // Закрытие отдельного окна сеанса — вернуть его во вкладку
            if msg == WM_CLOSE {
                let id = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as u32;
                if let Some(app) = super::APP.get() {
                    super::attach_on_main(app, id);
                }
                return LRESULT(0);
            }
            if msg == WM_TIMER && wp.0 == RESIZE_TIMER {
                let _ = KillTimer(Some(hwnd), RESIZE_TIMER);
                notify_resized(hwnd);
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
    }

    const RESIZE_TIMER: usize = 1;

    /// WTS_SESSION_UNLOCK: константы нет в крейте windows
    const WTS_SESSION_UNLOCK: u32 = 8;

    /// Диагностика клавиатуры RDP в %LOCALAPPDATA%\RDPMgrCoffee\rdp-diag.log.
    pub fn diag(s: String) {
        if let Ok(base) = std::env::var("LOCALAPPDATA") {
            let dir = format!("{}\\RDPMgrCoffee", base);
            let _ = std::fs::create_dir_all(&dir);
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(format!("{}\\rdp-diag.log", dir)) {
                use std::io::Write;
                let _ = writeln!(f, "{}", s);
            }
        }
    }

    /// Синтетические отпускания «залипших» модификаторов: LL-хук FreeRDP пересылает
    /// injected-события серверу как обычные (фильтра injected нет), сервер отпускает клавиши.
    fn release_stuck_modifiers(trigger: &str) {
        unsafe {
            use windows::Win32::UI::Input::KeyboardAndMouse::{
                GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VIRTUAL_KEY,
            };
            let vks = super::unheld_modifiers(|vk| GetAsyncKeyState(vk as i32) as u16 & 0x8000 != 0);
            let inputs: Vec<INPUT> = vks
                .iter()
                .map(|&vk| INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT { wVk: VIRTUAL_KEY(vk), wScan: 0, dwFlags: KEYEVENTF_KEYUP, time: 0, dwExtraInfo: 0 },
                    },
                })
                .collect();
            let n = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
            diag(format!("release modifiers trigger={} injected={}/{}", trigger, n, vks.len()));
        }
    }

    /// Какому окну сеанса хост уже сообщил о фокусе письмом (host hwnd -> child hwnd).
    static FOCUS_NOTIFIED: LazyLock<Mutex<HashMap<isize, isize>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

    /// Пропорции сеанса (host hwnd -> разрешение /size) для /smart-sizing: окно сеанса
    /// вписываем в хост с сохранением пропорций. None/отсутствует — окно на весь хост.
    static ASPECT: LazyLock<Mutex<HashMap<isize, (i32, i32)>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

    /// Последний отправленный FreeRDP размер (host hwnd) — для защиты от промежуточных
    /// уменьшений при восстановлении/разворачивании окна (resize_delay).
    static LAST_SIZE: LazyLock<Mutex<HashMap<isize, (i32, i32)>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

    pub fn set_aspect(host: isize, aspect: Option<(i32, i32)>) {
        let mut m = ASPECT.lock().unwrap();
        match aspect {
            Some(a) => m.insert(host, a),
            None => m.remove(&host),
        };
    }

    fn child_rect(host: HWND, tw: i32, th: i32) -> (i32, i32, i32, i32) {
        match ASPECT.lock().unwrap().get(&(host.0 as isize)) {
            Some(&(sw, sh)) => super::fit_rect(tw, th, sw, sh),
            None => (0, 0, tw, th),
        }
    }

    /// Окно принадлежит потоку FreeRDP: синхронные MoveWindow/SetParent/ShowWindow
    /// блокируют наш UI-поток, пока тот поток качает сообщения. При обрыве VPN поток
    /// FreeRDP может зависнуть — поэтому перестановки окна только асинхронные,
    /// а перед синхронными операциями проверяем, жив ли поток.
    pub fn alive(h: HWND) -> bool {
        unsafe { SendMessageTimeoutW(h, WM_NULL, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG | SMTO_NORMAL, 100, None).0 != 0 }
    }

    /// SetForegroundWindow синхронно деактивирует прежнее foreground-окно —
    /// если его поток завис, не трогаем (как focus()).
    fn foreground_safe(h: HWND) {
        unsafe {
            let fg = GetForegroundWindow();
            let tid = GetWindowThreadProcessId(fg, None);
            let mut gti: GUITHREADINFO = std::mem::zeroed();
            gti.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
            if GetGUIThreadInfo(tid, &mut gti).is_ok() && !gti.hwndFocus.0.is_null() && !alive(gti.hwndFocus) {
                return;
            }
            let _ = SetForegroundWindow(h);
        }
    }

    fn move_async(h: HWND, x: i32, y: i32, w: i32, hh: i32, show: bool) {
        // SetParent связывает очереди ввода, а со связанными очередями даже
        // SWP_ASYNCWINDOWPOS синхронен — зависший поток не трогаем вовсе
        if !alive(h) {
            return;
        }
        unsafe {
            let mut flags = SWP_NOACTIVATE | SWP_NOZORDER | SWP_ASYNCWINDOWPOS;
            if show {
                flags |= SWP_SHOWWINDOW;
            }
            let _ = SetWindowPos(h, None, x, y, w, hh, flags);
        }
    }

    /// Повторно отправить окну FreeRDP WM_SIZE + WM_EXITSIZEMOVE —
    /// по ним он пересчитывает разрешение (/dynamic-resolution) или масштаб (/smart-sizing).
    unsafe fn notify_resized(host: HWND) {
        let mut rc = Default::default();
        if GetClientRect(host, &mut rc).is_err() {
            return;
        }
        if let Ok(child) = GetWindow(host, GW_CHILD) {
            let (_, _, fw, fh) = child_rect(host, rc.right, rc.bottom);
            LAST_SIZE.lock().unwrap().insert(host.0 as isize, (fw, fh));
            let lp = LPARAM((((fh as u32 & 0xffff) << 16) | (fw as u32 & 0xffff)) as isize);
            let _ = PostMessageW(Some(child), WM_SIZE, WPARAM(0), lp);
            let _ = PostMessageW(Some(child), WM_EXITSIZEMOVE, WPARAM(0), LPARAM(0));
        }
    }

    fn register() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let wc = WNDCLASSW {
                lpfnWndProc: Some(host_proc),
                hInstance: hinst.into(),
                lpszClassName: w!("connmgr_rdp_host"),
                hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                ..Default::default()
            };
            RegisterClassW(&wc);
        });
    }

    /// Вызывать в главном потоке. owner — главное окно приложения.
    pub fn create(parent: isize, id: u32) -> Result<isize, String> {
        register();
        unsafe {
            let hinst = GetModuleHandleW(None).map_err(|e| e.to_string())?;
            let h = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                w!("connmgr_rdp_host"),
                w!(""),
                WS_POPUP | WS_CLIPCHILDREN,
                0,
                0,
                10,
                10,
                Some(HWND(parent as _)),
                None,
                Some(hinst.into()),
                None,
            )
            .map_err(|e| format!("Не удалось создать окно RDP: {}", e))?;
            SetWindowLongPtrW(h, GWLP_USERDATA, id as isize);
            // Уведомления о блокировке/разблокировке ПК (Win+L) для сброса залипших модификаторов
            let _ = windows::Win32::System::RemoteDesktop::WTSRegisterSessionNotification(
                h,
                windows::Win32::System::RemoteDesktop::NOTIFY_FOR_THIS_SESSION,
            );
            Ok(h.0 as isize)
        }
    }

    /// x, y — в клиентских координатах главного окна (физические пиксели).
    pub fn place(hwnd: isize, owner: isize, x: i32, y: i32, w: i32, h: i32, visible: bool) {
        unsafe {
            let owner = HWND(owner as _);
            // Главное окно свёрнуто — не показываем (Windows сама вернёт при восстановлении)
            let visible = visible && !IsIconic(owner).as_bool();
            let mut pt = windows::Win32::Foundation::POINT { x, y };
            let _ = windows::Win32::Graphics::Gdi::ClientToScreen(owner, &mut pt);
            let flags = if visible { SWP_SHOWWINDOW } else { SWP_HIDEWINDOW };
            let _ = SetWindowPos(
                HWND(hwnd as _),
                None,
                pt.x,
                pt.y,
                w.max(1),
                h.max(1),
                flags | SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER,
            );
            // Сразу подтянуть окно сеанса под новый размер хоста: WM_SIZE может не
            // прийти (размер не изменился), а окно сеанса — отстать (полноэкранный режим)
            if let Ok(child) = GetWindow(HWND(hwnd as _), GW_CHILD) {
                let (cx, cy, cw, ch) = child_rect(HWND(hwnd as _), w.max(1), h.max(1));
                move_async(child, cx, cy, cw, ch, false);
            }
        }
    }

    /// Страховка: окно FreeRDP должно быть видимым и занимать всю область хоста.
    /// FreeRDP иногда создаёт/пересоздаёт своё окно (после переподключения, через шлюз)
    /// уже после нашего последнего WM_SIZE, и оно остаётся крошечным или скрытым.
    pub fn fixup(hwnd: isize, pid: u32, full: bool) {
        unsafe {
            let host = HWND(hwnd as _);
            if !IsWindowVisible(host).as_bool() {
                return;
            }
            // Быстрый путь: дочернее окно уже встроено и занимает всю клиентскую область —
            // не перечисляем все окна системы (EnumWindows на UI-потоке каждые 400 мс на сеанс).
            // adopt нужен при отсутствии дочернего окна (фаза подключения) и на полном тике (диалоги)
            let mut rc = Default::default();
            if GetClientRect(host, &mut rc).is_err() {
                return;
            }
            let (fx, fy, fw, fh) = child_rect(host, rc.right, rc.bottom);
            let mut hr = Default::default();
            let _ = GetWindowRect(host, &mut hr);
            let settled = GetWindow(host, GW_CHILD).ok().is_some_and(|c| {
                let mut cr = Default::default();
                GetWindowRect(c, &mut cr).is_ok()
                    && cr.left == hr.left + fx
                    && cr.top == hr.top + fy
                    && cr.right - cr.left == fw
                    && cr.bottom - cr.top == fh
                    && IsWindowVisible(c).as_bool()
            });
            if full || !settled {
                adopt(host, pid);
            }
            if let Ok(child) = GetWindow(host, GW_CHILD) {
                let mut cr = Default::default();
                let _ = GetWindowRect(child, &mut cr);
                let (cw, ch) = (cr.right - cr.left, cr.bottom - cr.top);
                // О фокусе сообщаем письмом один раз на новое окно сеанса (системный фокус
                // не отдаём: его ждёт LL-хук клавиатуры). Периодический WM_SETFOCUS слал бы
                // серверу focus-in каждые 400 мс — сервер отпускает зажатые кнопки мыши,
                // и выделение «отжималось» через секунду.
                use windows::Win32::UI::Input::KeyboardAndMouse::GetFocus;
                let mut notified = FOCUS_NOTIFIED.lock().unwrap();
                if notified.get(&hwnd).copied() != Some(child.0 as isize) {
                    if GetFocus() == host {
                        let _ = PostMessageW(Some(child), WM_SETFOCUS, WPARAM(0), LPARAM(0));
                    }
                    notified.insert(hwnd, child.0 as isize);
                }
                let (x, y, fw, fh) = child_rect(host, rc.right, rc.bottom);
                if cw != fw || ch != fh || cr.left != hr.left + x || cr.top != hr.top + y || !IsWindowVisible(child).as_bool() {
                    move_async(child, x, y, fw, fh, true);
                    let scale = ASPECT.lock().unwrap().contains_key(&hwnd);
                    let last = LAST_SIZE.lock().unwrap().get(&hwnd).copied();
                    SetTimer(Some(host), RESIZE_TIMER, super::resize_delay(scale, rc.right, rc.bottom, last), None);
                }
            }
        }
    }

    /// Окна процесса FreeRDP вне вкладки: главное окно встраиваем,
    /// диалоги (запрос пароля, сертификат) поднимаем поверх приложения.
    unsafe fn adopt(host: HWND, pid: u32) {
        struct Ctx {
            pid: u32,
            found: Vec<HWND>,
        }
        extern "system" fn cb(h: HWND, lp: LPARAM) -> windows::core::BOOL {
            unsafe {
                let ctx = &mut *(lp.0 as *mut Ctx);
                let mut p = 0u32;
                GetWindowThreadProcessId(h, Some(&mut p));
                if p == ctx.pid {
                    ctx.found.push(h);
                }
            }
            true.into()
        }
        let mut ctx = Ctx { pid, found: vec![] };
        let _ = EnumWindows(Some(cb), LPARAM(&mut ctx as *mut Ctx as isize));
        for h in ctx.found {
            if !IsWindowVisible(h).as_bool() {
                continue;
            }
            let mut buf = [0u16; 64];
            let n = GetClassNameW(h, &mut buf) as usize;
            let class = String::from_utf16_lossy(&buf[..n]);
            if class == "FreeRDP" {
                // Встроенное окно не переставляем каждые 2 с: SetParent/MoveWindow
                // во время перетаскивания сбрасывали захват мыши
                if GetParent(h).ok() == Some(host) {
                    continue;
                }
                // Зависший поток FreeRDP (обрыв VPN) не должен вешать наш UI-поток
                if !alive(h) {
                    continue;
                }
                // Главное окно сеанса оказалось отдельным — встраиваем во вкладку
                let style = GetWindowLongPtrW(h, GWL_STYLE) as u32;
                let style = (style & !(WS_POPUP.0 | WS_CAPTION.0 | WS_THICKFRAME.0 | WS_SYSMENU.0)) | WS_CHILD.0;
                SetWindowLongPtrW(h, GWL_STYLE, style as isize);
                let _ = SetParent(h, Some(host));
                let mut rc = Default::default();
                let _ = GetClientRect(host, &mut rc);
                let (x, y, fw, fh) = child_rect(host, rc.right, rc.bottom);
                move_async(h, x, y, fw, fh, false);
            } else {
                let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
                if ex & WS_EX_TOPMOST.0 == 0 && alive(h) {
                    let _ = SetWindowPos(h, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW | SWP_ASYNCWINDOWPOS);
                    foreground_safe(h);
                }
            }
        }
    }

    /// Превратить хост в обычное окно с рамкой (открепление вкладки).
    pub fn detach(hwnd: isize, title: &str) {
        unsafe {
            let h = HWND(hwnd as _);
            let mut wr = Default::default();
            let _ = GetWindowRect(h, &mut wr);
            SetWindowLongPtrW(h, GWLP_HWNDPARENT, 0);
            SetWindowLongPtrW(h, GWL_STYLE, (WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN).0 as isize);
            SetWindowLongPtrW(h, GWL_EXSTYLE, WS_EX_APPWINDOW.0 as isize);
            let t: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
            let _ = SetWindowTextW(h, windows::core::PCWSTR(t.as_ptr()));
            // Размер с учётом рамки: клиентская область остаётся как была
            let mut r = windows::Win32::Foundation::RECT { left: 0, top: 0, right: wr.right - wr.left, bottom: wr.bottom - wr.top };
            let _ = AdjustWindowRectEx(&mut r, WS_OVERLAPPEDWINDOW, false, WS_EX_APPWINDOW);
            let _ = SetWindowPos(
                h,
                Some(HWND_TOP),
                wr.left + 24,
                wr.top + 24,
                r.right - r.left,
                r.bottom - r.top,
                SWP_FRAMECHANGED | SWP_SHOWWINDOW,
            );
            foreground_safe(h);
            focus(hwnd);
        }
    }

    /// Вернуть хост во вкладку: снова окно без рамки поверх главного.
    pub fn attach(hwnd: isize, owner: isize) {
        unsafe {
            let h = HWND(hwnd as _);
            // как show(): без синхронного WM_SHOWWINDOW потоку FreeRDP
            let _ = SetWindowPos(h, None, 0, 0, 0, 0, SWP_HIDEWINDOW | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
            SetWindowLongPtrW(h, GWL_STYLE, (WS_POPUP | WS_CLIPCHILDREN).0 as isize);
            SetWindowLongPtrW(h, GWL_EXSTYLE, WS_EX_TOOLWINDOW.0 as isize);
            SetWindowLongPtrW(h, GWLP_HWNDPARENT, owner);
            let _ = SetWindowPos(h, None, 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        }
    }

    /// Сделать сеанс активным: фокус хосту (его ждёт LL-хук), хост сообщит окну FreeRDP о фокусе.
    pub fn focus(hwnd: isize) {
        unsafe {
            use windows::Win32::UI::Input::KeyboardAndMouse::{SetActiveWindow, SetFocus};
            // SetFocus синхронно шлёт WM_KILLFOCUS потоку текущего фокуса —
            // не вешаемся на чужом зависшем окне
            let fg = GetForegroundWindow();
            let tid = GetWindowThreadProcessId(fg, None);
            let mut gti: GUITHREADINFO = std::mem::zeroed();
            gti.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
            if GetGUIThreadInfo(tid, &mut gti).is_ok() && !gti.hwndFocus.0.is_null() && !alive(gti.hwndFocus) {
                return;
            }
            let h = HWND(hwnd as _);
            let _ = SetActiveWindow(h);
            let _ = SetFocus(Some(h));
        }
    }

    /// Объект задания для процесса FreeRDP (завершить вместе с программой).
    pub fn job_new(process: isize) -> isize {
        use windows::Win32::System::JobObjects::*;
        unsafe {
            let Ok(job) = CreateJobObjectW(None, windows::core::PCWSTR::null()) else { return 0 };
            let mut lim = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            lim.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let _ = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &lim as *const _ as *const _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if AssignProcessToJobObject(job, windows::Win32::Foundation::HANDLE(process as _)).is_err() {
                let _ = windows::Win32::Foundation::CloseHandle(job);
                return 0;
            }
            job.0 as isize
        }
    }

    /// Разрешить/запретить процессам задания читать и менять буфер обмена.
    pub fn job_clip(job: isize, allow: bool) -> bool {
        use windows::Win32::System::JobObjects::*;
        if job == 0 {
            return false;
        }
        let ui = JOBOBJECT_BASIC_UI_RESTRICTIONS {
            UIRestrictionsClass: if allow {
                JOB_OBJECT_UILIMIT(0)
            } else {
                JOB_OBJECT_UILIMIT_READCLIPBOARD | JOB_OBJECT_UILIMIT_WRITECLIPBOARD
            },
        };
        unsafe {
            SetInformationJobObject(
                windows::Win32::Foundation::HANDLE(job as _),
                JobObjectBasicUIRestrictions,
                &ui as *const _ as *const _,
                std::mem::size_of::<JOBOBJECT_BASIC_UI_RESTRICTIONS>() as u32,
            )
            .is_ok()
        }
    }

    pub fn job_close(job: isize) {
        if job != 0 {
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(windows::Win32::Foundation::HANDLE(job as _));
            }
        }
    }

    /// Пока доступ был закрыт, FreeRDP не видел новых копирований — сообщаем ему,
    /// что буфер изменился, чтобы сервер получил текущее содержимое.
    pub fn nudge_clipboard(pid: u32) {
        unsafe {
            let msg_parent = HWND(-3isize as _); // HWND_MESSAGE
            let mut prev: Option<HWND> = None;
            loop {
                let Ok(h) = FindWindowExW(Some(msg_parent), prev, w!("ClipboardHiddenMessageProcessor"), windows::core::PCWSTR::null()) else { break };
                if h.0.is_null() {
                    break;
                }
                let mut wpid = 0u32;
                GetWindowThreadProcessId(h, Some(&mut wpid));
                if wpid == pid {
                    let _ = PostMessageW(Some(h), WM_CLIPBOARDUPDATE, WPARAM(0), LPARAM(0));
                }
                prev = Some(h);
            }
        }
    }

    /// Скрыть/показать окно сеанса (блокировка хранилища, открепленные окна).
    pub fn show(hwnd: isize, visible: bool) {
        unsafe {
            // ShowWindow шлёт WM_SHOWWINDOW потоку FreeRDP синхронно и вешает UI,
            // пока тот поток не очнётся (проба: 1347 мс на зависшем потоке после обрыва
            // VPN — «зависание после простоя» на автоблокировке). SWP_*WINDOWPOS
            // меняют видимость без сообщений дочернему потоку (проба: 0–3 мс).
            let flags = if visible { SWP_SHOWWINDOW } else { SWP_HIDEWINDOW };
            let _ = SetWindowPos(
                HWND(hwnd as _),
                None,
                0,
                0,
                0,
                0,
                flags | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    pub fn destroy(hwnd: isize) {
        FOCUS_NOTIFIED.lock().unwrap().remove(&hwnd);
        ASPECT.lock().unwrap().remove(&hwnd);
        LAST_SIZE.lock().unwrap().remove(&hwnd);
        unsafe {
            let _ = DestroyWindow(HWND(hwnd as _));
        }
    }
}

fn main_hwnd(app: &AppHandle) -> Result<isize, String> {
    // get_window, не get_webview_window: с предсозданным дочерним web-view окно
    // перестаёт быть «webview window» (is_webview_window), и поиск по метке вернул бы None
    let w = app
        .get_window("main")
        .ok_or("Главное окно не найдено")?;
    #[cfg(windows)]
    {
        Ok(w.hwnd().map_err(|e| e.to_string())?.0 as isize)
    }
    #[cfg(not(windows))]
    {
        let _ = w;
        Err("RDP во вкладке пока поддерживается только в Windows".into())
    }
}

async fn on_main<T: Send + 'static>(
    app: &AppHandle,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.run_on_main_thread(move || {
        let _ = tx.send(f());
    })
    .map_err(|e| e.to_string())?;
    rx.await.map_err(|e| e.to_string())
}

/// По умолчанию — системный Negotiate (Kerberos → NTLM), как у mstsc.
/// auth=ntlm — только встроенный NTLM FreeRDP (быстрее вне домена, но слабее).
fn use_kerberos(p: &ConnParams) -> bool {
    !p.opt("auth").eq_ignore_ascii_case("ntlm")
}

/// Безвредные ключи FreeRDP для поля «freerdp» записи: только изображение, звук и
/// производительность. Список разрешительный (fail-closed): запись может прийти из общей
/// коллекции, а пространство ключей FreeRDP не ограничено — запретительный список обходится
/// алиасами и ключами вроде /port (подменяет порт из /v) или /usb (проброс токенов).
/// Ключи, которыми управляет программа (адрес, учётные данные, сертификат, буфер обмена,
/// диски, размер окна, шлюз), сюда не входят.
const ALLOW_EXTRA: [&str; 24] = [
    "network", "fonts", "bpp", "compression", "gfx", "video", "audio-mode",
    "rfx", "nscodec", "nsc", "jpeg", "jpeg-quality",
    "bitmap-cache", "offscreen-cache", "glyph-cache", "gdi",
    "wallpaper", "window-drag", "menu-anims", "themes",
    "tcp-keepalive", "heartbeat", "timeout", "kbd",
];

/// Имя ключа FreeRDP: «/cert:ignore» → «cert», «+drives» → «drives», «-sec-nla» → «sec-nla»
fn extra_key(a: &str) -> String {
    a.trim_start_matches(['/', '+', '-']).split([':', '=']).next().unwrap_or("").to_ascii_lowercase()
}

fn check_extra(a: &str) -> Result<(), String> {
    let k = extra_key(a);
    // Алиасы FreeRDP приводим к каноническому имени, чтобы проверка не зависела от написания
    let k = match k.as_str() {
        "gw" => "gateway",
        "pass-the-hash" => "pth",
        _ => k.as_str(),
    };
    if !ALLOW_EXTRA.contains(&k) {
        return Err(format!(
            "Параметр FreeRDP «{}» нельзя задать в поле «Дополнительно»: разрешены только безвредные ключи изображения и производительности (network, fonts, bpp, compression, gfx, video, кодеки, кеши)",
            a
        ));
    }
    Ok(())
}

/// Параметры уходят в FreeRDP построчно — перевод строки в значении добавил бы чужой ключ.
fn no_newlines(label: &str, v: &str) -> Result<(), String> {
    if v.contains(['\r', '\n', '\0']) {
        return Err(format!("{} содержит перевод строки — такое подключение не запускается", label));
    }
    Ok(())
}

fn build_args(p: &ConnParams, hwnd: isize, w: i32, h: i32, pin: Option<&str>, legacy: Option<&str>) -> Result<Vec<String>, String> {
    for (label, v) in [
        ("Адрес", &p.host),
        ("Логин", &p.username),
        ("Домен", &p.domain),
        ("Пароль", &p.password),
    ] {
        no_newlines(label, v)?;
    }
    if let Some((a, u, d, pw)) = &p.gateway {
        for (label, v) in [("Адрес шлюза", a), ("Логин шлюза", u), ("Домен шлюза", d), ("Пароль шлюза", pw)] {
            no_newlines(label, v)?;
        }
    }
    // IPv6 без скобок неотличим от host:port (fe80::1:3389) — /v: всегда со скобками и портом
    let host = if p.host.contains(':') {
        format!("[{}]:{}", p.host, p.port.unwrap_or(3389))
    } else {
        match p.port {
            Some(port) => format!("{}:{}", p.host, port),
            None => p.host.clone(),
        }
    };
    // Сертификат: отпечаток, подтверждённый пользователем (rdpcert), иначе запоминание при первом входе.
    // cert_check сравнивает без учёта регистра — здесь тоже, иначе «Ignore» молча стал бы tofu
    let cert = if p.opt("cert").eq_ignore_ascii_case("ignore") {
        "ignore".to_string()
    } else {
        pin.unwrap_or("").to_string()
    };
    let cert = if cert.is_empty() { "tofu".to_string() } else { cert };
    let mut a: Vec<String> = vec![
        format!("/v:{}", host),
        format!("/title:{}", p.name.chars().map(|c| if c.is_control() { ' ' } else { c }).collect::<String>()),
        format!("/cert:{}", cert),
        format!("/parent-window:{}", hwnd),
        "+auto-reconnect".into(),
        // Панель подключения FreeRDP нужна только в полноэкранном режиме
        "/floatbar:sticky:off,default:hidden,show:fullscreen".into(),
    ];
    // Старый TLS: OpenSSL 3 по умолчанию отвергает TLS < 1.2 и слабые шифры, а FreeRDP
    // жёстко ставит минимум TLS 1.2 — mstsc/Schannel при этом подключается. Снижаем
    // только когда rustls-проверка заранее увидела устаревшие параметры (unchecked);
    // enforce — по пробе версии, иначе сервер со слабыми шифрами, но TLS 1.2, не примет 1.0
    match legacy {
        Some("auto") => a.push("/tls:seclevel:0".into()),
        Some(v) => a.push(format!("/tls:seclevel:0,enforce:{}", v)),
        None => {}
    }
    // Проверка подлинности без Kerberos: вне домена Windows ищет контроллер домена
    // десятки секунд, прежде чем перейти на NTLM. auth=kerberos — как в mstsc.
    if !use_kerberos(p) {
        a.push("/auth-pkg-list:!kerberos".into());
    }
    // Буфер обмена включён по умолчанию (как в mstsc), clipboard=off — выключить
    if p.opt("clipboard").eq_ignore_ascii_case("off") {
        a.push("-clipboard".into());
    } else {
        a.push("/clipboard:direction-to:all,files-to:all".into());
    }
    a.extend(resolution_args(&p.opt("resolution"), w, h, legacy.is_some())?);
    if !p.username.is_empty() {
        a.push(format!("/u:{}", p.username));
    }
    if !p.domain.is_empty() {
        a.push(format!("/d:{}", p.domain));
    }
    if !p.password.is_empty() {
        a.push(format!("/p:{}", p.password));
    }
    if p.flag("admin") {
        a.push("/admin".into());
    }
    if p.flag("sound") {
        a.push("/sound:sys:winmm".into());
    }
    if p.flag("microphone") {
        a.push("/microphone:sys:winmm".into());
    }
    match p.opt("drives") {
        "" | "0" | "false" | "no" => {}
        v if crate::conn::is_truthy(v) || v.eq_ignore_ascii_case("all") => a.push("/drives".into()),
        path => a.push(format!("/drive:share,{}", path)),
    }
    if p.flag("printers") {
        a.push("/printer".into());
    }
    if p.flag("smartcard") {
        a.push("/smartcard".into());
    }
    if let Some((addr, gu, gd, gp)) = &p.gateway {
        for (label, v) in [("адрес", addr), ("логин", gu), ("домен", gd), ("пароль", gp)] {
            if v.contains(',') {
                return Err(format!("{} шлюза содержит запятую — FreeRDP так не умеет", label));
            }
        }
        let mut g = format!("/gateway:g:{}", addr);
        if !gu.is_empty() {
            g.push_str(&format!(",u:{}", gu));
        }
        if !gd.is_empty() {
            g.push_str(&format!(",d:{}", gd));
        }
        if !gp.is_empty() {
            g.push_str(&format!(",p:{}", gp));
        }
        // Классический HTTP-транспорт, как у mstsc. С WebSocket FreeRDP на части
        // шлюзов ждёт ~2 минуты, прежде чем откатиться. gwtransport=auto — как в FreeRDP.
        match p.opt("gwtransport") {
            "auto" => {}
            "rpc" => g.push_str(",type:rpc"),
            "websocket" => g.push_str(",type:http"),
            _ => g.push_str(",type:http,no-websockets"),
        }
        a.push(g);
    }
    // Дополнительные параметры FreeRDP для опытных пользователей
    for extra in p.opt("freerdp").split_whitespace() {
        check_extra(extra)?;
        a.push(extra.to_string());
    }
    // Параметры уходят в FreeRDP построчно: ни один собранный аргумент (путь диска,
    // разрешение, заголовок) не вправе содержать перевод строки — это был бы чужой ключ
    for arg in &a {
        no_newlines("Параметр FreeRDP", arg)?;
    }
    Ok(a)
}

/// Сеанс завершён пользователем или сервером штатно — это не ошибка.
fn normal_end(text: &str) -> bool {
    [
        "ERRINFO_LOGOFF_BY_USER",
        "ERRINFO_RPC_INITIATED_DISCONNECT_BY_USER",
        "ERRINFO_RPC_INITIATED_LOGOFF",
        "ERRINFO_RPC_INITIATED_DISCONNECT",
        "ERRINFO_DISCONNECTED_BY_OTHERCONNECTION",
    ]
    .iter()
    .any(|c| text.contains(c))
}

/// Последние строки ошибок из вывода FreeRDP.
fn log_errors(text: &str) -> String {
    if normal_end(text) {
        return String::new();
    }
    let errs: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("[ERROR]"))
        .map(|l| l.rsplit(" - ").next().unwrap_or(l).trim())
        .collect();
    let tail: Vec<&str> = errs.iter().rev().take(3).rev().copied().collect();
    let joined = tail.join("\n");
    if joined.contains("AUTHENTICATION_FAILED") || joined.contains("LOGON_FAILURE") {
        return "Неверный логин или пароль".into();
    }
    if joined.contains("ACCESS_DENIED") {
        return "Сервер или шлюз отклонил учётные данные".into();
    }
    if joined.contains("CONNECT_TRANSPORT_FAILED") || joined.contains("DNS_NAME_NOT_FOUND") {
        return format!("Сервер недоступен\n{}", joined);
    }
    if joined.contains("TLS_CONNECT_FAILED") {
        return format!("Сервер не согласовал TLS (устаревшие протокол/шифры или сертификат)\n{}", joined);
    }
    joined
}

/// Отказ аутентификации: неверный/пустой пароль, 401 шлюза, истёкший пароль.
/// Интерфейс по этому признаку запрашивает одноразовый пароль, как mstsc.
fn auth_denied(text: &str) -> bool {
    [
        "ERRCONNECT_ACCESS_DENIED",
        "ERRCONNECT_LOGON_FAILURE",
        "ERRCONNECT_PASSWORD_EXPIRED",
        "ERRCONNECT_PASSWORD_MUST_CHANGE",
        "ERRCONNECT_ACCOUNT_RESTRICTION",
        "AUTHENTICATION_FAILED",
    ]
    .iter()
    .any(|c| text.contains(c))
}

/// Проверить сертификаты RD-шлюза и сервера до запуска FreeRDP (с подтверждением пользователя).
/// Возвращает значение /cert: для FreeRDP (None — оставить «tofu») и признак старого TLS:
/// None — современный, "auto" — понизить seclevel, "1.0"/"1.1" — плюс enforce версии.
async fn cert_check(app: &AppHandle, id: u32, p: &ConnParams) -> Result<(Option<String>, Option<&'static str>), String> {
    if p.opt("cert").eq_ignore_ascii_case("ignore") {
        // Отпечаток не проверяем, но старый TLS определить надо: иначе старый сервер
        // получит дефолтный seclevel OpenSSL (TLS 1.0/1.1 выключены) и сбросит handshake
        let (h, port, rdp) = match &p.gateway {
            Some((addr, ..)) => {
                let (h, port) = split_host_port(addr, 443);
                (h, port, false)
            }
            None => (p.host.clone(), p.port.unwrap_or(3389), true),
        };
        let legacy = match crate::rdpcert::fetch(&h, port, rdp).await {
            Err(e) if e.starts_with(crate::rdpcert::TLS_UNSUPPORTED) => {
                Some(crate::net::old_tls_version(&h, port, rdp).await)
            }
            _ => None,
        };
        return Ok((None, legacy));
    }
    let path = app
        .state::<crate::sessions::Sessions>()
        .known_hosts
        .lock()
        .unwrap()
        .with_file_name("known_rdp");
    // Подтвердить отпечаток: новый — спросить, изменился — предупредить
    let confirm = |what: String, host_id: String, fp: String| {
        let path = path.clone();
        async move {
            let known = crate::rdpcert::known(&path, &host_id);
            if known.as_deref() == Some(fp.as_str()) {
                return Ok(());
            }
            // UNCHECKED — метка «проверить заранее не удалось», а не отпечаток: впервые
            // полученный настоящий отпечаток — это новый сервер, а не «смена» (UNCHECKED в «Был» бессмыслен)
            let known = known.filter(|k| k != "UNCHECKED");
            let (title, msg, danger) = match &known {
                Some(old) => (
                    "СЕРТИФИКАТ ИЗМЕНИЛСЯ",
                    format!(
                        "Сертификат {} {} не совпадает с запомненным!

Это бывает при замене сертификата, но может означать перехват соединения — тогда пароль попадёт злоумышленнику.

Был (SHA-256):
{}

Сейчас:
{}

Доверять новому сертификату?",
                        what, host_id, crate::rdpcert::pretty(old), crate::rdpcert::pretty(&fp)
                    ),
                    true,
                ),
                None => (
                    "Новый сервер",
                    format!(
                        "Подключение к {} {} впервые.

Отпечаток сертификата (SHA-256):
{}

Сверьте его с администратором сервера, если есть сомнения. Доверять этому серверу?",
                        what, host_id, crate::rdpcert::pretty(&fp)
                    ),
                    false,
                ),
            };
            if crate::sessions::ask(app, id, "confirm", title, &msg, danger).await.is_none() {
                return Err("Сертификат не принят — подключение отменено".to_string());
            }
            crate::rdpcert::remember(&path, &host_id, &fp)?;
            Ok::<(), String>(())
        }
    };
    if let Some((addr, ..)) = &p.gateway {
        // Шлюз проверяем сами; сервер за шлюзом напрямую недоступен — для него FreeRDP запомнит
        // сертификат при первом входе (tofu)
        let (h, port) = split_host_port(addr, 443);
        let host_id = if h.contains(':') { format!("[{}]:{}", h, port) } else { format!("{}:{}", h, port) };
        let legacy = match crate::rdpcert::fetch(&h, port, false).await {
            Ok(fp) => {
                confirm("RD-шлюза".into(), host_id, fp).await?;
                None
            }
            Err(e) if e.starts_with(crate::rdpcert::TLS_UNSUPPORTED) => {
                unchecked(app, id, &path, "RD-шлюза", &host_id).await?;
                Some(crate::net::old_tls_version(&h, port, false).await)
            }
            Err(e) => return Err(e),
        };
        return Ok((None, legacy));
    }
    let port = p.port.unwrap_or(3389);
    let host_id = if p.host.contains(':') { format!("[{}]:{}", p.host, port) } else { format!("{}:{}", p.host, port) };
    match crate::rdpcert::fetch(&p.host, port, true).await {
        Ok(fp) => {
            confirm("RDP-сервера".into(), host_id, fp.clone()).await?;
            Ok((Some(crate::rdpcert::freerdp_pin(&[&fp])), None))
        }
        Err(e) if e.starts_with(crate::rdpcert::TLS_UNSUPPORTED) => {
            unchecked(app, id, &path, "RDP-сервера", &host_id).await?;
            Ok((None, Some(crate::net::old_tls_version(&p.host, port, true).await)))
        }
        Err(e) => Err(e),
    }
}

/// Лестница старого TLS: сервер за RD-шлюзом напрямую не пробится, поэтому после
/// сбоя handshake пробуем старее — как mstsc-совместимый откат, но только по факту сбоя.
/// С 1.0 wraps на modern: запомненная ступень могла устареть (сервер обновился).
fn tls_retry_next(eff: &str, errors: &str) -> Option<&'static str> {
    if !(errors.contains("BIO_do_handshake failed") || errors.contains("tls_retry_write_records")) {
        return None;
    }
    match eff {
        "" | "auto" | "modern" => Some("1.1"),
        "1.1" => Some("1.0"),
        "1.0" => Some("modern"),
        _ => None,
    }
}

/// host:port сервера (за шлюзом — именно он старый, а не шлюз) для файла rdp_tls.
fn tls_host_id(p: &ConnParams) -> String {
    let port = p.port.unwrap_or(3389);
    if p.host.contains(':') { format!("[{}]:{}", p.host, port) } else { format!("{}:{}", p.host, port) }
}

fn tls_file(app: &AppHandle) -> PathBuf {
    app.state::<crate::sessions::Sessions>().known_hosts.lock().unwrap().with_file_name("rdp_tls")
}

/// Запомненная ступень старого TLS: подбор лестницы не должен крутиться каждый запуск.
fn learned_tls(app: &AppHandle, p: &ConnParams) -> Option<&'static str> {
    let text = std::fs::read_to_string(tls_file(app)).ok()?;
    let id = tls_host_id(p);
    for line in text.lines() {
        let Some((h, stage)) = line.split_once(' ') else { continue };
        if h == id {
            return match stage {
                "1.0" => Some("1.0"),
                "1.1" => Some("1.1"),
                "auto" => Some("auto"),
                _ => None,
            };
        }
    }
    None
}

fn remember_tls(app: &AppHandle, p: &ConnParams, stage: &str) {
    let path = tls_file(app);
    let id = tls_host_id(p);
    let prefix = format!("{} ", id);
    let mut lines: Vec<String> = std::fs::read_to_string(&path)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.starts_with(&prefix))
        .map(String::from)
        .collect();
    lines.push(format!("{} {}", id, stage));
    let _ = std::fs::write(path, lines.join("\n") + "\n");
}

/// Сервер снова говорит на современном TLS — убрать устаревшую запомненную ступень.
fn forget_tls(app: &AppHandle, p: &ConnParams) {
    let path = tls_file(app);
    let Ok(text) = std::fs::read_to_string(&path) else { return };
    let prefix = format!("{} ", tls_host_id(p));
    let kept: Vec<&str> = text.lines().filter(|l| !l.starts_with(&prefix)).collect();
    let _ = std::fs::write(path, kept.join("\n") + "\n");
}

/// host:port с поддержкой IPv6: [адрес]:port, голый IPv6 (порт только в скобках), host:port.
fn split_host_port(addr: &str, default_port: u16) -> (String, u16) {
    if let Some(rest) = addr.strip_prefix('[') {
        if let Some((h, tail)) = rest.split_once(']') {
            let port = tail.strip_prefix(':').and_then(|p| p.parse().ok()).unwrap_or(default_port);
            return (h.to_string(), port);
        }
    }
    if addr.matches(':').count() >= 2 {
        return (addr.to_string(), default_port);
    }
    match addr.rsplit_once(':') {
        Some((h, pt)) if !h.is_empty() && pt.parse::<u16>().is_ok() => (h.to_string(), pt.parse().unwrap()),
        _ => (addr.to_string(), default_port),
    }
}

/// Сервер говорит только на старых версиях TLS/шифрах, сертификат заранее не получить.
/// Один раз спросить и дальше доверить FreeRDP режим tofu: сертификат запоминается при
/// первом входе автоматически, без проверки центра сертификации.
async fn unchecked(app: &AppHandle, id: u32, path: &std::path::Path, what: &str, host_id: &str) -> Result<(), String> {
    if crate::rdpcert::known(path, host_id).as_deref() == Some("UNCHECKED") {
        return Ok(());
    }
    let msg = format!(
        "Не удалось заранее проверить сертификат {} {}: сервер использует устаревшие параметры TLS.\n\nFreeRDP доверит сертификату сервера при первом входе автоматически (режим «доверие при первом подключении», без проверки центра сертификации) и примет устаревшие протокол/шифры сервера — уровень безопасности TLS будет понижен. Перехват в момент первого подключения остался бы незамеченным.\n\nПодключиться? Вопрос больше не появится для этого адреса.",
        what, host_id
    );
    if crate::sessions::ask(app, id, "confirm", "Сертификат не проверен заранее", &msg, false).await.is_none() {
        return Err("Подключение отменено".into());
    }
    crate::rdpcert::remember(path, host_id, "UNCHECKED")?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn open(app: &AppHandle, id: u32, mut p: ConnParams, x: i32, y: i32, w: i32, h: i32, log_enabled: bool) -> Result<(), String> {
    let (pin, probed) = cert_check(app, id, &p).await?;
    // Приоритет: повтор лестницы > ручной выбор в записи > запомненная ступень > проба
    let want = if !p.opt("tls-legacy").is_empty() { p.opt("tls-legacy") } else { p.opt("tls") };
    let legacy = match want {
        "modern" => None,
        "1.0" => Some("1.0"),
        "1.1" => Some("1.1"),
        "auto" => Some("auto"),
        _ => learned_tls(app, &p).or(probed),
    };
    p.opts.insert("tls-eff".into(), legacy.unwrap_or("modern").into());
    let parent = main_hwnd(app)?;
    let _ = APP.set(app.clone());
    #[cfg(not(windows))]
    {
        let _ = (parent, id, p, x, y, w, h, log_enabled);
        return Err("RDP пока поддерживается только в Windows".into());
    }
    #[cfg(windows)]
    {
        let hwnd = on_main(app, move || win::create(parent, id)).await??;
        // Всё после создания окна — под единой обработкой ошибок: любой отказ обязан
        // уничтожить hwnd и убить уже запущенный процесс, иначе окно/процесс осиротеют
        let res = async {
            on_main(app, move || {
                win::place(hwnd, parent, x, y, w, h, true);
                win::focus(hwnd);
            })
            .await?;
            let args = build_args(&p, hwnd, w, h, pin.as_deref(), legacy)?;
            // Пропорции /smart-sizing-сеанса: окно сеанса вписывается в вкладку
            // с сохранением пропорций (FreeRDP сам растягивает без пропорций)
            let aspect = if args.iter().any(|a| a == "/smart-sizing") {
                args.iter().find_map(|a| a.strip_prefix("/size:")).and_then(|s| {
                    let (sw, sh) = s.split_once('x')?;
                    Some((sw.parse::<i32>().ok()?, sh.parse::<i32>().ok()?))
                })
            } else {
                None
            };
            win::set_aspect(hwnd, aspect);

            // Журнал на диск — только если включён в настройках (там адреса и логины).
            // Без журнала вывод FreeRDP (только ошибки) держим в памяти — для сообщения об ошибке.
            let last_log = std::env::temp_dir().join("connmgr-rdp-last.log");
            let log_path = std::env::temp_dir().join(format!("connmgr-rdp-{}-{}.log", std::process::id(), id));
            if !log_enabled {
                let _ = std::fs::remove_file(&last_log);
            }
            // Только существующий файл: относительный запасной путь искался бы в текущем
            // каталоге, куда можно подложить чужой wfreerdp.exe
            let exe = FREERDP_EXE
                .get()
                .filter(|p| p.is_file())
                .cloned()
                .ok_or("FreeRDP не найден — выполните scripts/build-freerdp.sh (см. README)")?;
            let mut cmd = Command::new(&exe);
            // Провайдер OpenSSL legacy (MD4) нужен для NTLM — без него не проходит
            // вход на RD-шлюз и NLA по паролю
            if let Some(dir) = exe.parent().map(|d| d.join("ossl-modules")).filter(|d| d.is_dir()) {
                cmd.env("OPENSSL_MODULES", dir);
            }
            // С журналом — этапы подключения (видно, где задержка); без — только ошибки
            cmd.env("WLOG_LEVEL", if log_enabled { "INFO" } else { "ERROR" });
            // Встроенный NTLM FreeRDP вместо системного SSPI — без задержек на поиск KDC
            if !use_kerberos(&p) {
                cmd.env("WINPR_NATIVE_SSPI", "0");
            }
            cmd.arg("/args-from:stdin").stdin(Stdio::piped());
            if log_enabled {
                let log = std::fs::File::create(&log_path).map_err(|e| e.to_string())?;
                let log2 = log.try_clone().map_err(|e| e.to_string())?;
                cmd.stdout(Stdio::from(log)).stderr(Stdio::from(log2));
            } else {
                cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
            }
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
            }
            let mut child = cmd
                .spawn()
                .map_err(|e| format!("Не удалось запустить FreeRDP ({}): {}", exe.display(), e))?;
            if let Some(mut stdin) = child.stdin.take() {
                if let Err(e) = stdin.write_all(args.join("\n").as_bytes()) {
                    let _ = child.kill();
                    return Err(format!("Не удалось передать параметры FreeRDP: {}", e));
                }
            }
            let pid = child.id();
            let job = {
                use std::os::windows::io::AsRawHandle;
                win::job_new(child.as_raw_handle() as isize)
            };
            // Без объекта задания не работает ни изоляция буфера обмена, ни гарантированное
            // завершение процесса при закрытии вкладки — отказ, а не сеанс с ложными гарантиями
            if job == 0 {
                let _ = child.kill();
                return Err("Не удалось создать объект задания Windows — изоляция сеанса невозможна".into());
            }
            // Вывод FreeRDP без журнала: последние строки — в памяти
            let mem_log: Arc<Mutex<std::collections::VecDeque<String>>> = Default::default();
            for pipe in [
                child.stdout.take().map(|s| Box::new(s) as Box<dyn std::io::Read + Send>),
                child.stderr.take().map(|s| Box::new(s) as Box<dyn std::io::Read + Send>),
            ]
            .into_iter()
            .flatten()
            {
                let buf = mem_log.clone();
                std::thread::spawn(move || {
                    use std::io::BufRead;
                    for line in std::io::BufReader::new(pipe).lines().map_while(Result::ok) {
                        let mut b = buf.lock().unwrap();
                        b.push_back(line);
                        if b.len() > 200 {
                            b.pop_front();
                        }
                    }
                });
            }
            let clip = !p.opt("clipboard").eq_ignore_ascii_case("off");
            let locked = *app.state::<Rdp>().locked.lock().unwrap();
            let child = Arc::new(Mutex::new(child));
            app.state::<Rdp>().sessions.lock().unwrap().insert(
                id,
                RdpSession { hwnd, child: child.clone(), pid, job, clip, clip_on: true, active: true, rect: (x, y, w, h, !locked), detached: false },
            );
            // Новая вкладка активна; если хранилище уже заблокировано — сразу скрыть
            sync_clipboard(app);
            if locked {
                let _ = on_main(app, move || win::show(hwnd, false)).await;
            }
            emit_status(app, id, "connected", "");

            let app2 = app.clone();
            let p_auth = p.clone();
            std::thread::spawn(move || {
                let mut tick = 0u32;
                let mut hung = 0u32;
                let mut watchdog = false;
                let code = loop {
                    if let Ok(Some(st)) = child.lock().unwrap().try_wait() {
                        break st.code().unwrap_or(-1);
                    }
                    // watchdog: прикреплённый (SetParent) зависший ребёнок вешает UI-поток
                    // и делает процесс неубиваемым (проба kbd_probe step7). ~4 с без ответа
                    // на пинг — убиваем ребёнка: очередь ввода освобождается, UI оживает
                    unsafe {
                        if let Ok(ch) = windows::Win32::UI::WindowsAndMessaging::GetWindow(
                            windows::Win32::Foundation::HWND(hwnd as _),
                            windows::Win32::UI::WindowsAndMessaging::GW_CHILD,
                        ) {
                            if win::alive(ch) {
                                hung = 0;
                            } else {
                                hung += 1;
                            }
                            if hung >= 10 && !watchdog {
                                let _ = child.lock().unwrap().kill();
                                watchdog = true;
                            }
                        }
                    }
                    // Полный обход окон системы — не чаще раза в 2 с в установившемся режиме;
                    // пока окно сеанса не встроено, fixup сам делает adopt каждый вызов
                    let full = tick % 5 == 0;
                    let _ = app2.run_on_main_thread(move || win::fixup(hwnd, pid, full));
                    tick = tick.wrapping_add(1);
                    std::thread::sleep(Duration::from_millis(400));
                };
                let removed = app2.state::<Rdp>().sessions.lock().unwrap().remove(&id);
                let killed = removed.is_none();
                if let Some(s) = &removed {
                    win::job_close(s.job);
                }
                // Потоки чтения успевают дочитать вывод завершившегося процесса
                std::thread::sleep(Duration::from_millis(150));
                let text = if log_enabled {
                    let t = std::fs::read_to_string(&log_path).unwrap_or_default();
                    // Журнал последнего сеанса оставляем для диагностики (включён в настройках)
                    let _ = std::fs::rename(&log_path, &last_log);
                    t
                } else {
                    mem_log.lock().unwrap().iter().cloned().collect::<Vec<_>>().join("\n")
                };
                let mut errors = log_errors(&text);
                // Kerberos не договорился (сервер вне домена, нет KDC) — интерфейс повторит через NTLM,
                // как делает mstsc. Только если Kerberos не выбран в записи явно.
                if use_kerberos(&p_auth) && !p_auth.opt("auth").eq_ignore_ascii_case("kerberos") && !errors.is_empty()
                    && (errors.contains("SECURITY_NEGO_CONNECT_FAILED") || errors.contains("NEGO_FAILURE")
                        || errors.to_ascii_lowercase().contains("kerberos"))
                {
                    errors = format!("RDP_RETRY_NTLM\n{}", errors);
                }
                // Отказ аутентификации (пустой/неверный пароль, 401 шлюза) — интерфейс
                // запросит одноразовый пароль и повторит, как mstsc. После NTLM-повтора:
                // если Kerberos не договорился, сначала пробуем NTLM без пароля
                if !errors.is_empty() && !errors.starts_with("RDP_RETRY_NTLM") && !killed && !watchdog && auth_denied(&text) {
                    errors = format!("RDP_ASK_PASS\n{}", errors);
                }
                if watchdog {
                    errors = format!("WATCHDOG: FreeRDP не отвечал ~4 с — сеанс завершён принудительно\n{}", errors);
                }
                // Успешный сеанс на пониженной ступени — запоминаем, чтобы не подбирать снова
                if errors.is_empty() && !watchdog {
                    let eff = p_auth.opt("tls-eff");
                    if matches!(eff, "auto" | "1.1" | "1.0") {
                        remember_tls(&app2, &p_auth, eff);
                    } else if eff == "modern" {
                        forget_tls(&app2, &p_auth);
                    }
                }
                // Старый TLS (сервер за шлюзом не пробится): интерфейс повторит со ступенью ниже
                if !killed && !watchdog {
                    if let Some(next) = tls_retry_next(p_auth.opt("tls-eff"), &errors) {
                        errors = format!("RDP_RETRY_TLS:{}\n{}", next, errors);
                    }
                }
                let _ = app2.run_on_main_thread(move || win::destroy(hwnd));
                if killed || code == 0 || errors.is_empty() {
                    emit_status(&app2, id, "closed", "");
                } else {
                    emit_status(&app2, id, "error", errors);
                }
            });
            Ok::<(), String>(())
        }
        .await;
        if let Err(e) = res {
            let _ = on_main(app, move || win::destroy(hwnd)).await;
            return Err(e);
        }
        Ok(())
    }
}

pub fn place(app: &AppHandle, id: u32, x: i32, y: i32, w: i32, h: i32, visible: bool, active: bool) {
    let locked = *app.state::<Rdp>().locked.lock().unwrap();
    let visible = visible && !locked;
    let hwnd = {
        let st = app.state::<Rdp>();
        let mut g = st.sessions.lock().unwrap();
        g.get_mut(&id).and_then(|s| {
            let was_visible = s.rect.4;
            s.rect = (x, y, w, h, visible);
            s.active = active;
            // Открепленное окно живёт само по себе
            (!s.detached).then_some((s.hwnd, visible && !was_visible))
        })
    };
    let owner = main_hwnd(app).unwrap_or(0);
    #[cfg(windows)]
    if let Some((hwnd, shown)) = hwnd {
        let _ = app.run_on_main_thread(move || {
            win::place(hwnd, owner, x, y, w, h, visible);
            // Вкладку RDP открыли/переключились на неё — сразу можно работать мышью и клавиатурой
            if shown {
                win::focus(hwnd);
            }
        });
    }
    #[cfg(not(windows))]
    let _ = (hwnd, owner, x, y, w, h, visible);
    sync_clipboard(app);
}

/// Буфер обмена открыт только активному сеансу: активной вкладке или открепленному окну,
/// и только пока хранилище не заблокировано. Остальные сеансы буфер не видят и не меняют.
/// Видимость окна НЕ критерий: диалоги и сворачивание прячут окно, но отрезать буфер
/// работающего сеанса нельзя — иначе буфер «отваливается» на время каждого диалога.
fn sync_clipboard(app: &AppHandle) {
    let locked = *app.state::<Rdp>().locked.lock().unwrap();
    let st = app.state::<Rdp>();
    let mut g = st.sessions.lock().unwrap();
    for (id, s) in g.iter_mut() {
        let allow = s.clip && !locked && (s.detached || s.active);
        if allow != s.clip_on {
            #[cfg(windows)]
            {
                // Состояние меняем только при успехе: при отказе job_clip следующий sync
                // повторит попытку, а clip_on не соврёт об изоляции буфера
                if win::job_clip(s.job, allow) {
                    if allow {
                        win::nudge_clipboard(s.pid);
                    }
                    s.clip_on = allow;
                    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
                    win::diag(format!("clip t={} session={} allow={} active={} detached={} locked={}", t, id, allow, s.active, s.detached, locked));
                }
            }
            #[cfg(not(windows))]
            {
                s.clip_on = allow;
            }
        }
    }
}

/// Блокировка хранилища: скрыть все окна сеансов (и открепленные), закрыть им буфер обмена.
/// Разблокировка — вернуть как было.
pub fn set_locked(app: &AppHandle, locked: bool) {
    *app.state::<Rdp>().locked.lock().unwrap() = locked;
    if locked {
        crate::web::hide_all(app);
    } else {
        crate::web::show_all(app);
    }
    let all: Vec<(isize, bool, (i32, i32, i32, i32, bool))> = app
        .state::<Rdp>()
        .sessions
        .lock()
        .unwrap()
        .values()
        .map(|s| (s.hwnd, s.detached, s.rect))
        .collect();
    sync_clipboard(app);
    let owner = main_hwnd(app).unwrap_or(0);
    #[cfg(windows)]
    let _ = app.run_on_main_thread(move || {
        for (h, detached, (x, y, w, hh, v)) in all {
            if locked {
                win::show(h, false);
            } else if detached {
                win::show(h, true);
            } else {
                win::place(h, owner, x, y, w, hh, v);
            }
        }
    });
    #[cfg(not(windows))]
    let _ = (all, owner);
}

/// Открепить сеанс в отдельное окно.
pub fn detach(app: &AppHandle, id: u32, title: String) -> Result<(), String> {
    let hwnd = {
        let st = app.state::<Rdp>();
        let mut g = st.sessions.lock().unwrap();
        let s = g.get_mut(&id).ok_or("Сеанс не найден")?;
        s.detached = true;
        s.hwnd
    };
    #[cfg(windows)]
    let _ = app.run_on_main_thread(move || win::detach(hwnd, &title));
    #[cfg(not(windows))]
    let _ = (hwnd, title);
    sync_clipboard(app);
    Ok(())
}

/// Вернуть сеанс во вкладку (из команды интерфейса).
pub fn attach(app: &AppHandle, id: u32) {
    let app2 = app.clone();
    let _ = app.run_on_main_thread(move || attach_on_main(&app2, id));
}

/// Вызывать в главном потоке.
fn attach_on_main(app: &AppHandle, id: u32) {
    let found = {
        let st = app.state::<Rdp>();
        let mut g = st.sessions.lock().unwrap();
        g.get_mut(&id).filter(|s| s.detached).map(|s| {
            s.detached = false;
            (s.hwnd, s.rect)
        })
    };
    let Some((hwnd, (x, y, w, h, visible))) = found else { return };
    let owner = main_hwnd(app).unwrap_or(0);
    #[cfg(windows)]
    {
        win::attach(hwnd, owner);
        win::place(hwnd, owner, x, y, w, h, visible);
        if visible {
            win::focus(hwnd);
        }
    }
    #[cfg(not(windows))]
    let _ = (hwnd, owner, x, y, w, h, visible);
    use tauri::Emitter;
    let _ = app.emit("rdp-docked", id);
    sync_clipboard(app);
}

/// Главное окно сдвинули/развернули — переставить окна сеансов.
pub fn reposition_all(app: &AppHandle) {
    let all: Vec<(isize, (i32, i32, i32, i32, bool))> = app
        .state::<Rdp>()
        .sessions
        .lock()
        .unwrap()
        .values()
        .filter(|s| !s.detached)
        .map(|s| (s.hwnd, s.rect))
        .collect();
    if all.is_empty() {
        return;
    }
    let owner = main_hwnd(app).unwrap_or(0);
    #[cfg(windows)]
    let _ = app.run_on_main_thread(move || {
        for (h, (x, y, w, hh, v)) in all {
            win::place(h, owner, x, y, w, hh, v);
        }
    });
    #[cfg(not(windows))]
    let _ = (all, owner);
}

pub fn close(app: &AppHandle, id: u32) -> bool {
    let s = app.state::<Rdp>().sessions.lock().unwrap().remove(&id);
    match s {
        Some(s) => {
            let _ = s.child.lock().unwrap().kill();
            // Закрыть и объект задания: иначе handle утекает до выхода программы,
            // а KILL_ON_JOB_CLOSE не срабатывает для возможных дочерних процессов
            win::job_close(s.job);
            true
        }
        None => false,
    }
}

pub fn close_all(app: &AppHandle) {
    let all: Vec<RdpSession> = app.state::<Rdp>().sessions.lock().unwrap().drain().map(|(_, s)| s).collect();
    for s in all {
        let _ = s.child.lock().unwrap().kill();
        win::job_close(s.job);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn injection_and_unsafe_extras_rejected() {
        let base = ConnParams { name: "a\nb".into(), protocol: "rdp".into(), host: "h".into(), ..Default::default() };
        // имя с переводом строки — просто заголовок окна, без новой строки
        let a = build_args(&base, 1, 800, 600, None, None).unwrap();
        assert!(a.iter().all(|x| !x.contains('\n')));
        for (field, val) in [("password", "x\n/drives"), ("username", "u\r\n/cert:ignore"), ("host", "h\n/proxy:http://evil")] {
            let mut p = base.clone();
            match field {
                "password" => p.password = val.into(),
                "username" => p.username = val.into(),
                _ => p.host = val.into(),
            }
            assert!(build_args(&p, 1, 800, 600, None, None).is_err(), "{} не отклонён", field);
        }
        for bad in ["/cert:ignore", "+drives", "/drive:c,C:\\", "/sec:rdp", "-sec-nla", "/log-level:TRACE", "/proxy:http://x", "/tls:seclevel:0", "/p:x"] {
            let mut p = base.clone();
            p.opts.insert("freerdp".into(), bad.into());
            assert!(build_args(&p, 1, 800, 600, None, None).is_err(), "{} пропущен", bad);
        }
        let mut p = base.clone();
        p.opts.insert("freerdp".into(), "/network:lan +fonts /bpp:32".into());
        assert!(build_args(&p, 1, 800, 600, None, None).is_ok());
        let a = build_args(&base, 1, 800, 600, Some("deny,fingerprint:sha256:AB"), None).unwrap();
        assert!(a.contains(&"/cert:deny,fingerprint:sha256:AB".to_string()));
    }

    /// Лестница старого TLS: только по маркеру сбоя handshake и не глубже 1.0
    #[test]
    fn tls_retry_ladder() {
        let err = "[freerdp_tls_handshake]: BIO_do_handshake failed";
        assert_eq!(tls_retry_next("", err), Some("1.1"));
        assert_eq!(tls_retry_next("auto", err), Some("1.1"));
        assert_eq!(tls_retry_next("modern", err), Some("1.1"));
        assert_eq!(tls_retry_next("1.1", err), Some("1.0"));
        // wrap на modern: запомненная ступень могла устареть
        assert_eq!(tls_retry_next("1.0", err), Some("modern"));
        assert_eq!(tls_retry_next("", "ERRCONNECT_LOGON_FAILURE"), None);
        assert_eq!(tls_retry_next("", "tls_retry_write_records failure"), Some("1.1"));
    }

    /// Залипшие модификаторы: отпускаем только не зажатые физически
    #[test]
    fn unheld_modifiers_skips_pressed() {
        assert_eq!(unheld_modifiers(|_| false), MODIFIER_VKS.to_vec());
        assert!(unheld_modifiers(|_| true).is_empty());
        let held = [0x5Bu16, 0xA2];
        let vks = unheld_modifiers(|vk| held.contains(&vk));
        assert_eq!(vks.len(), 6);
        assert!(!vks.contains(&0x5B) && !vks.contains(&0xA2));
    }

    /// Старый TLS: seclevel понижаем всегда, enforce — только если пробник увидел старую версию
    #[test]
    fn legacy_tls_seclevel_and_enforce() {
        let base = ConnParams { name: "a".into(), protocol: "rdp".into(), host: "h".into(), ..Default::default() };
        let a = build_args(&base, 1, 800, 600, None, None).unwrap();
        assert!(!a.iter().any(|x| x.starts_with("/tls:")));
        let a = build_args(&base, 1, 800, 600, None, Some("auto")).unwrap();
        assert!(a.contains(&"/tls:seclevel:0".to_string()));
        // у старого сервера нет канала disp — масштабирование под окно вместо dynamic-resolution
        assert!(a.contains(&"/smart-sizing".to_string()));
        assert!(!a.contains(&"/dynamic-resolution".to_string()));
        for (v, arg) in [("1.0", "/tls:seclevel:0,enforce:1.0"), ("1.1", "/tls:seclevel:0,enforce:1.1")] {
            let a = build_args(&base, 1, 800, 600, None, Some(v)).unwrap();
            assert!(a.contains(&arg.to_string()), "{}", v);
            assert!(a.contains(&"/smart-sizing".to_string()), "{}", v);
        }
    }

    #[test]
    fn resolution_modes_scaling_vs_dynamic() {
        // auto/dynamic: разрешение следует за окном (как mstsc)
        let a = resolution_args("auto", 800, 600, false).unwrap();
        assert_eq!(a, vec!["/size:800x600".to_string(), "/dynamic-resolution".to_string()]);
        let a = resolution_args("", 800, 600, false).unwrap();
        assert_eq!(a, vec!["/size:800x600".to_string(), "/dynamic-resolution".to_string()]);
        let a = resolution_args("dynamic", 800, 600, false).unwrap();
        assert_eq!(a, vec!["/size:800x600".to_string(), "/dynamic-resolution".to_string()]);
        // минимумы как прежде
        let a = resolution_args("auto", 100, 100, false).unwrap();
        assert!(a.contains(&"/size:640x480".to_string()));
        // на старом сервере — масштаб (нет канала disp)
        let a = resolution_args("auto", 800, 600, true).unwrap();
        assert!(a.contains(&"/smart-sizing".to_string()));
        assert!(!a.contains(&"/dynamic-resolution".to_string()));
        // scale и фиксированное: картинка под окно
        let a = resolution_args("scale", 800, 600, false).unwrap();
        assert_eq!(a, vec!["/size:800x600".to_string(), "/smart-sizing".to_string()]);
        let a = resolution_args("1280x720", 800, 600, false).unwrap();
        assert_eq!(a, vec!["/size:1280x720".to_string(), "/smart-sizing".to_string()]);
        assert!(resolution_args("800x600\n/cert:ignore", 800, 600, false).is_err());
        assert!(resolution_args("abc", 800, 600, false).is_err());
    }

    #[test]
    fn resize_delay_guards_transient_shrink() {
        // рост и первое сообщение — после устаканивания
        assert_eq!(resize_delay(false, 1600, 900, None), 300);
        assert_eq!(resize_delay(false, 1600, 900, Some((800, 600))), 300);
        // уменьшение держим 1.5 с: промежуточный минимальный размер не уходит на сервер
        assert_eq!(resize_delay(false, 900, 560, Some((1600, 900))), 1500);
        // масштаб: обычная задержка
        assert_eq!(resize_delay(true, 900, 560, Some((1600, 900))), 200);
    }

    #[test]
    fn fit_rect_preserves_aspect_and_centers() {
        // ландшафтный сеанс в портретной вкладке: по ширине, поля сверху/снизу
        assert_eq!(fit_rect(600, 780, 1920, 1080), (0, 221, 600, 337));
        // портретный сеанс в ландшафтной вкладке: по высоте, поля по бокам
        assert_eq!(fit_rect(1600, 950, 600, 780), (435, 0, 730, 950));
        // совпадение пропорций 1:1
        assert_eq!(fit_rect(800, 600, 800, 600), (0, 0, 800, 600));
        // увеличение тоже пропорционально
        assert_eq!(fit_rect(1600, 1200, 800, 600), (0, 0, 1600, 1200));
    }

    #[test]
    fn newline_injection_via_resolution_and_drives_rejected() {
        let base = ConnParams { name: "a".into(), protocol: "rdp".into(), host: "h".into(), ..Default::default() };
        let mut p = base.clone();
        p.opts.insert("resolution".into(), "800x600\n/cert:ignore".into());
        assert!(build_args(&p, 1, 800, 600, None, None).is_err(), "resolution с инъекцией пропущен");
        let mut p = base.clone();
        p.opts.insert("drives".into(), "C:\\share\n/cert:ignore\n/drives".into());
        assert!(build_args(&p, 1, 800, 600, None, None).is_err(), "drives с инъекцией пропущен");
        let mut p = base.clone();
        p.opts.insert("resolution".into(), "1280x720".into());
        assert!(build_args(&p, 1, 800, 600, None, None).is_ok(), "обычное разрешение отклонено");
    }

    #[test]
    fn extras_allowlist_is_fail_closed() {
        let base = ConnParams { name: "a".into(), protocol: "rdp".into(), host: "h".into(), ..Default::default() };
        // Обходы запретительного списка: /port подменяет порт из /v, проброс устройств,
        // ключи под управлением программы, алиасы шлюза и pass-the-hash
        for bad in [
            "/port:13389", "/usb:auto", "/serial:COM1", "/parallel:LPT1", "/smartcard", "/printer",
            "/microphone:sys:winmm", "/clipboard:direction-to:all", "/size:640x480", "/parent-window:1",
            "/gw:g:evil:443", "/pass-the-hash:00000000000000000000000000000000", "/pth:hash",
            "/args-from:evil.txt", "/v:evil", "/g:evil", "/gu:x", "/gd:x", "/gp:x", "/u:x", "/d:x",
            "/home-drive", "/redirect-prefer:rdp", "/sspi-module:evil", "/auth-pkg-list:!kerberos",
            "/encryption:low", "/tls-seclevel:0", "/cert-tofu", "/kbd-list",
        ] {
            let mut p = base.clone();
            p.opts.insert("freerdp".into(), bad.into());
            assert!(build_args(&p, 1, 800, 600, None, None).is_err(), "{} пропущен", bad);
        }
        for good in ["/network:lan", "+fonts", "-fonts", "/bpp:32", "/gfx:RFX", "/compression", "-glyph-cache", "/jpeg-quality:80"] {
            let mut p = base.clone();
            p.opts.insert("freerdp".into(), good.into());
            assert!(build_args(&p, 1, 800, 600, None, None).is_ok(), "{} отклонён", good);
        }
    }

    #[test]
    fn logoff_is_not_an_error() {
        let logoff = "[ERROR][com.freerdp.core] - [rdp_set_error_info]: ERRINFO_LOGOFF_BY_USER [0x0001000C]";
        assert_eq!(log_errors(logoff), "");
        let fail = "[ERROR][com.freerdp.core] - [nla_recv_pdu]: ERRCONNECT_LOGON_FAILURE [0x00020014]";
        assert_eq!(log_errors(fail), "Неверный логин или пароль");
        let p = ConnParams { protocol: "rdp".into(), host: "h".into(), ..Default::default() };
        assert!(use_kerberos(&p), "Kerberos по умолчанию");
        let mut n = p.clone();
        n.opts.insert("auth".into(), "ntlm".into());
        assert!(!use_kerberos(&n));
    }

    #[test]
    fn args() {
        let mut p = ConnParams {
            name: "srv".into(),
            protocol: "rdp".into(),
            host: "10.0.0.5".into(),
            port: Some(3390),
            username: "ivan".into(),
            password: "secret".into(),
            domain: "CORP".into(),
            ..Default::default()
        };
        p.opts.insert("admin".into(), "1".into());
        p.gateway = Some(("gw.corp:443".into(), "g".into(), "".into(), "gp".into()));
        let a = build_args(&p, 1234, 1000, 700, None, None).unwrap();
        assert!(a.contains(&"/v:10.0.0.5:3390".to_string()));
        assert!(a.contains(&"/parent-window:1234".to_string()));
        assert!(a.contains(&"/admin".to_string()));
        assert!(a.contains(&"/gateway:g:gw.corp:443,u:g,p:gp,type:http,no-websockets".to_string()));
        // auto: разрешение под окно (как mstsc), скачки гасятся задержкой resize_delay
        assert!(a.contains(&"/dynamic-resolution".to_string()));
        assert!(!a.contains(&"/smart-sizing".to_string()));
        // v78: учётные данные и сертификат закреплены тестом
        assert!(a.contains(&"/u:ivan".to_string()));
        assert!(a.contains(&"/d:CORP".to_string()));
        assert!(a.contains(&"/p:secret".to_string()));
        assert!(a.contains(&"/cert:tofu".to_string()));
        assert!(a.contains(&"/clipboard:direction-to:all,files-to:all".to_string()));
    }

    /// v78: буфер обмена, фиксированное разрешение, диски, cert=ignore в любом регистре (v3)
    #[test]
    fn clipboard_resolution_drives_cert_cases() {
        let base = ConnParams { name: "a".into(), protocol: "rdp".into(), host: "h".into(), ..Default::default() };
        let mut p = base.clone();
        p.opts.insert("clipboard".into(), "off".into());
        let a = build_args(&p, 1, 800, 600, None, None).unwrap();
        assert!(a.contains(&"-clipboard".to_string()));
        assert!(!a.iter().any(|x| x.starts_with("/clipboard:")));

        let mut p = base.clone();
        p.opts.insert("resolution".into(), "1280x720".into());
        let a = build_args(&p, 1, 800, 600, None, None).unwrap();
        assert!(a.contains(&"/size:1280x720".to_string()));
        assert!(a.contains(&"/smart-sizing".to_string()));
        assert!(!a.contains(&"/dynamic-resolution".to_string()));

        let mut p = base.clone();
        p.opts.insert("drives".into(), "C:\\share".into());
        let a = build_args(&p, 1, 800, 600, None, None).unwrap();
        assert!(a.contains(&"/drive:share,C:\\share".to_string()));
        for v in ["1", "true", "yes", "all", "да", "on", "TRUE"] {
            let mut p = base.clone();
            p.opts.insert("drives".into(), v.into());
            assert!(build_args(&p, 1, 800, 600, None, None).unwrap().contains(&"/drives".to_string()), "drives={}", v);
        }

        // cert=ignore сравнивается без учёта регистра — как в cert_check
        for v in ["ignore", "Ignore", "IGNORE"] {
            let mut p = base.clone();
            p.opts.insert("cert".into(), v.into());
            let a = build_args(&p, 1, 800, 600, None, None).unwrap();
            assert!(a.contains(&"/cert:ignore".to_string()), "cert={}", v);
        }
        // Подтверждённый отпечаток важнее tofu
        let a = build_args(&base, 1, 800, 600, Some("deny,fingerprint:sha256:AB"), None).unwrap();
        assert!(a.contains(&"/cert:deny,fingerprint:sha256:AB".to_string()));
    }

    /// v33: IPv6 в /v: всегда в скобках с портом; split_host_port разбирает все формы
    #[test]
    fn ipv6_host_bracketed() {
        let mut p = ConnParams { name: "a".into(), protocol: "rdp".into(), host: "fe80::1".into(), ..Default::default() };
        let a = build_args(&p, 1, 800, 600, None, None).unwrap();
        assert!(a.contains(&"/v:[fe80::1]:3389".to_string()));
        p.port = Some(3390);
        let a = build_args(&p, 1, 800, 600, None, None).unwrap();
        assert!(a.contains(&"/v:[fe80::1]:3390".to_string()));
        assert_eq!(split_host_port("[fe80::1]:444", 443), ("fe80::1".to_string(), 444));
        assert_eq!(split_host_port("[fe80::1]", 443), ("fe80::1".to_string(), 443));
        assert_eq!(split_host_port("fe80::1", 443), ("fe80::1".to_string(), 443));
        assert_eq!(split_host_port("gw.corp:443", 443), ("gw.corp".to_string(), 443));
        assert_eq!(split_host_port("gw.corp", 443), ("gw.corp".to_string(), 443));
        assert_eq!(split_host_port("gw.corp:99999", 443), ("gw.corp:99999".to_string(), 443));
    }

    /// v78: запятая в адресе шлюза и переводы строк в домене/шлюзе/gwtransport отвергаются
    #[test]
    fn gateway_comma_and_newlines_rejected() {
        let base = ConnParams { name: "a".into(), protocol: "rdp".into(), host: "h".into(), ..Default::default() };
        let mut p = base.clone();
        p.gateway = Some(("gw:443,evil".into(), "u".into(), "".into(), "".into()));
        assert!(build_args(&p, 1, 800, 600, None, None).is_err());
        let mut p = base.clone();
        p.domain = "CORP\n/cert:ignore".into();
        assert!(build_args(&p, 1, 800, 600, None, None).is_err());
        let mut p = base.clone();
        p.gateway = Some(("gw:443".into(), "u\n/x".into(), "".into(), "".into()));
        assert!(build_args(&p, 1, 800, 600, None, None).is_err());
        let mut p = base.clone();
        p.gateway = Some(("gw:443".into(), "u".into(), "".into(), "".into()));
        p.opts.insert("gwtransport".into(), "rpc\n/cert:ignore".into());
        // gwtransport сопоставляется, а не подставляется как есть: перевод строки
        // не попадает в аргументы, значение уходит в безопасную ветку по умолчанию
        let a = build_args(&p, 1, 800, 600, None, None).unwrap();
        assert!(a.iter().all(|x| !x.contains('\n')));
        assert!(a.iter().any(|x| x.contains("type:http,no-websockets")));
    }

    /// v78: каждый разрешённый ключ действительно проходит (цикл по всему ALLOW_EXTRA)
    #[test]
    fn every_allowed_extra_key_passes() {
        let base = ConnParams { name: "a".into(), protocol: "rdp".into(), host: "h".into(), ..Default::default() };
        for k in ALLOW_EXTRA {
            let mut p = base.clone();
            p.opts.insert("freerdp".into(), format!("/{}:x", k));
            assert!(build_args(&p, 1, 800, 600, None, None).is_ok(), "/{}:x отклонён", k);
        }
    }
}
