mod autofill;
mod bw;
mod clip;
mod conn;
mod mremoteng;
mod net;
mod tools;
mod transfer;
mod terminals;
mod web;
mod rdp;
mod rdpcert;
mod sessions;

use bw::{FolderV, ItemInput, ItemV, LoginResult, Secret, Status, Vault, VaultView};
use serde::Serialize;
use sessions::{Sessions, TermCmd};
use std::path::PathBuf;
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::{AppHandle, Manager, State};

type CmdResult<T> = Result<T, String>;

// ---------- Хранилище ----------

#[tauri::command]
async fn vault_status(vault: State<'_, Vault>) -> CmdResult<Status> {
    Ok(vault.status().await)
}

#[tauri::command]
async fn vault_login(vault: State<'_, Vault>, server: String, email: String, password: String) -> CmdResult<LoginResult> {
    vault.login_start(&server, &email, &password).await
}

#[tauri::command]
async fn vault_login_2fa(vault: State<'_, Vault>, provider: u8, code: String) -> CmdResult<LoginResult> {
    vault.login_two_factor(provider, &code).await
}

#[tauri::command]
async fn vault_login_new_device(vault: State<'_, Vault>, code: String) -> CmdResult<LoginResult> {
    vault.login_new_device(&code).await
}

#[tauri::command]
async fn vault_send_email_code(vault: State<'_, Vault>) -> CmdResult<()> {
    vault.send_email_code().await
}

/// Создать локальное хранилище (без Bitwarden).
#[tauri::command]
async fn vault_create_local(vault: State<'_, Vault>, password: String) -> CmdResult<()> {
    vault.create_local(&password).await
}

#[tauri::command]
async fn vault_change_local_password(vault: State<'_, Vault>, old: String, new: String) -> CmdResult<()> {
    vault.change_local_password(&old, &new).await
}

/// Резервная копия локального хранилища (зашифрованная) в «Загрузки».
#[tauri::command]
async fn vault_local_backup(app: AppHandle, vault: State<'_, Vault>) -> CmdResult<String> {
    let text = vault.local_backup().await?;
    let date = &bw_date();
    save_download(app, format!("RDPMgrCoffee — хранилище — {}.rdpvault", date), text)
}

fn bw_date() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let days = (secs / 86400) as i64;
    // civil_from_days
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{:04}-{:02}-{:02}", y, m, d)
}

#[tauri::command]
async fn vault_local_restore(vault: State<'_, Vault>, text: String) -> CmdResult<()> {
    vault.local_restore(&text).await
}

#[tauri::command]
async fn vault_unlock(app: AppHandle, vault: State<'_, Vault>, password: String) -> CmdResult<bool> {
    let r = vault.unlock(&password).await?;
    rdp::set_locked(&app, false);
    Ok(r)
}

#[tauri::command]
async fn vault_lock(app: AppHandle, vault: State<'_, Vault>) -> CmdResult<()> {
    vault.lock().await;
    // Пароль не должен оставаться в буфере до истечения TTL после блокировки
    clip::clear_if_secret();
    // Сеансы продолжают работать, но скрыты за экраном блокировки и без доступа к буферу обмена
    rdp::set_locked(&app, true);
    Ok(())
}

#[tauri::command]
async fn vault_logout(app: AppHandle, vault: State<'_, Vault>) -> CmdResult<()> {
    vault.logout().await;
    // Блокируем независимо от фронтенда: порядок invoke(vault_lock) после logout не гарантирован
    clip::clear_if_secret();
    rdp::set_locked(&app, true);
    Ok(())
}

/// Подсказка из прежней версии программы (com.user.connmgr, данные bw CLI):
/// сервер и почта для формы входа. Пароль не трогаем, старый каталог не удаляем.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LegacyHint {
    server: String,
    email: String,
}

#[tauri::command]
fn legacy_hint(app: AppHandle) -> Option<LegacyHint> {
    let old = app
        .path()
        .app_data_dir()
        .ok()?
        .parent()?
        .join("com.user.connmgr")
        .join("bw-data")
        .join("data.json");
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(old).ok()?).ok()?;
    let server = v["serverUrl"]
        .as_str()
        .or_else(|| v["environmentUrls"]["base"].as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let email = v["userEmail"].as_str().unwrap_or("").trim().to_string();
    if server.is_empty() && email.is_empty() {
        None
    } else {
        Some(LegacyHint { server, email })
    }
}

#[tauri::command]
async fn vault_sync(vault: State<'_, Vault>, force: bool) -> CmdResult<bool> {
    vault.sync(force).await
}

#[tauri::command]
async fn vault_view(vault: State<'_, Vault>) -> CmdResult<VaultView> {
    vault.view().await
}

#[tauri::command]
async fn item_secret(vault: State<'_, Vault>, id: String) -> CmdResult<Secret> {
    vault.secret(&id).await
}

#[tauri::command]
async fn item_save(vault: State<'_, Vault>, item: ItemInput) -> CmdResult<ItemV> {
    vault.save_item(item).await
}

#[tauri::command]
async fn item_move(vault: State<'_, Vault>, id: String, folder_id: Option<String>, to_root: Option<bool>, favorite: Option<bool>) -> CmdResult<ItemV> {
    // to_root = переместить в корень; folder_id = None без to_root — папку не менять
    let folder = if to_root.unwrap_or(false) { Some(String::new()) } else { folder_id };
    vault.move_item(&id, folder, favorite).await
}

#[tauri::command]
async fn item_delete(vault: State<'_, Vault>, id: String) -> CmdResult<()> {
    vault.delete_item(&id).await
}

#[tauri::command]
async fn folder_save(vault: State<'_, Vault>, id: Option<String>, name: String) -> CmdResult<FolderV> {
    vault.save_folder(id, &name).await
}

#[tauri::command]
async fn folder_delete(vault: State<'_, Vault>, id: String) -> CmdResult<()> {
    vault.delete_folder(&id).await
}

#[tauri::command]
fn generate_password(length: usize, upper: bool, lower: bool, digits: bool, symbols: bool) -> String {
    bw::crypto::generate_password(length, upper, lower, digits, symbols)
}

/// Скопировать секрет записи в буфер обмена, не передавая его в интерфейс.
#[tauri::command]
async fn item_copy(vault: State<'_, Vault>, id: String, what: String, clear_after: Option<u64>) -> CmdResult<()> {
    let sec = vault.secret(&id).await?;
    let value = match what.as_str() {
        "password" => sec.password,
        "sshkey" => sec.ssh_private_key,
        other => sec
            .fields
            .into_iter()
            .find(|f| f.name == other)
            .and_then(|f| f.value)
            .ok_or("Поле не найдено")?,
    };
    if value.is_empty() {
        return Err("Значение пустое".into());
    }
    clip::set(&value, clear_after, true)
}

#[tauri::command]
fn clipboard_set(text: String, clear_after: Option<u64>, secret: Option<bool>) -> CmdResult<()> {
    clip::set(&text, clear_after, secret.unwrap_or(false))
}

/// Палитра текущей темы для native-списка автозаполнения (фронтенд резолвит CSS-переменные)
#[tauri::command]
fn af_palette(p: autofill::PaletteInput) -> CmdResult<()> {
    autofill::set_palette(p);
    Ok(())
}

/// Политика сертификатов веб-вкладок: глобальный флаг + хосты-исключения из настроек
#[tauri::command]
fn web_cert_policy(global: bool, hosts: Vec<String>) -> CmdResult<()> {
    web::set_cert_policy(global, hosts);
    Ok(())
}

#[tauri::command]
fn clipboard_get() -> CmdResult<String> {
    clip::get()
}

// ---------- Сессии ----------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Opened {
    id: u32,
    /// term | rdp
    kind: String,
    protocol: String,
    title: String,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct OpenArgs {
    item_id: Option<String>,
    quick: Option<String>,
    quick_protocol: Option<String>,
    quick_username: Option<String>,
    quick_password: Option<String>,
    cols: u32,
    rows: u32,
    /// Область вкладки в физических пикселях (для RDP)
    rect: Option<[i32; 4]>,
    /// Писать журнал FreeRDP на диск (настройка «Журнал RDP»)
    #[serde(default)]
    rdp_log: bool,
    /// Повтор после неудачи Kerberos: только NTLM
    #[serde(default)]
    force_ntlm: bool,
    /// Повтор после сбоя TLS-handshake: ступень старого TLS ("1.1"/"1.0"/"auto")
    #[serde(default)]
    force_tls: Option<String>,
    /// Одноразовый пароль, введённый при подключении (не сохраняется в хранилище)
    #[serde(default)]
    password: Option<String>,
}


#[tauri::command]
async fn session_open(
    app: AppHandle,
    vault: State<'_, Vault>,
    sessions: State<'_, Sessions>,
    args: OpenArgs,
    on_data: Channel<InvokeResponseBody>,
) -> CmdResult<Opened> {
    let mut p = match (&args.item_id, &args.quick) {
        (Some(id), _) => conn::from_vault(&vault, id).await?,
        (None, Some(q)) => conn::from_quick(q, args.quick_protocol.as_deref().unwrap_or("ssh"))?,
        _ => return Err("Не указано, куда подключаться".into()),
    };
    if let Some(u) = args.quick_username.filter(|u| !u.is_empty()) {
        let (d, u) = conn::split_user(&u);
        p.username = u;
        if !d.is_empty() {
            p.domain = d;
        }
    }
    if let Some(pw) = args.quick_password.filter(|p| !p.is_empty()) {
        p.password = pw;
    }
    if let Some(pw) = args.password.filter(|p| !p.is_empty()) {
        conn::apply_once_password(&mut p, &pw);
    }
    let id = sessions.alloc_id();
    let title = p.name.clone();
    let protocol = p.protocol.clone();
    if p.protocol == "rdp" {
        if args.force_ntlm {
            p.opts.insert("auth".into(), "ntlm".into());
        }
        if let Some(stage) = args.force_tls.filter(|s| !s.is_empty()) {
            p.opts.insert("tls-legacy".into(), stage);
        }
        let [x, y, w, h] = args.rect.unwrap_or([0, 0, 1024, 768]);
        rdp::open(&app, id, p, x, y, w, h, args.rdp_log).await?;
        Ok(Opened { id, kind: "rdp".into(), protocol, title })
    } else {
        sessions::start_term(app.clone(), id, p, args.cols.max(10), args.rows.max(5), on_data);
        Ok(Opened { id, kind: "term".into(), protocol, title })
    }
}

#[tauri::command]
fn session_input(sessions: State<'_, Sessions>, id: u32, data: String) {
    sessions.send(id, TermCmd::Data(data.into_bytes()));
}

/// Двоичные данные в сеанс (VNC: сообщения клиента RFB)
#[tauri::command]
fn session_input_bytes(sessions: State<'_, Sessions>, id: u32, data: Vec<u8>) {
    sessions.send(id, TermCmd::Data(data));
}

#[tauri::command]
fn session_resize(sessions: State<'_, Sessions>, id: u32, cols: u32, rows: u32) {
    sessions.send(id, TermCmd::Resize(cols, rows));
}

#[tauri::command]
fn session_close(app: AppHandle, sessions: State<'_, Sessions>, id: u32) {
    if !rdp::close(&app, id) {
        sessions.send(id, TermCmd::Close);
    }
}

#[tauri::command]
fn rdp_place(app: AppHandle, id: u32, x: i32, y: i32, w: i32, h: i32, visible: bool, active: bool) {
    rdp::place(&app, id, x, y, w, h, visible, active);
}

#[tauri::command]
fn rdp_detach(app: AppHandle, id: u32, title: String) -> Result<(), String> {
    rdp::detach(&app, id, title)
}

#[tauri::command]
fn rdp_attach(app: AppHandle, id: u32) {
    rdp::attach(&app, id);
}

#[tauri::command]
fn prompt_answer(sessions: State<'_, Sessions>, id: u64, value: Option<String>) {
    sessions.answer(id, value);
}

#[tauri::command]
fn serial_ports() -> Vec<String> {
    sessions::serial_ports()
}

// ---------- Запуск ----------

fn clean(p: PathBuf) -> PathBuf {
    PathBuf::from(p.to_string_lossy().trim_start_matches(r"\\?\").to_string())
}

/// Файл среди ресурсов установленной программы; в режиме разработки — из папки проекта.
fn locate(app: &AppHandle, rel: &str) -> PathBuf {
    if let Ok(dir) = app.path().resource_dir() {
        let p = dir.join("resources").join(rel);
        if p.exists() {
            return clean(p);
        }
    }
    // Папка исходников — только в сборке для разработки. В установленной программе такой
    // путь (C:\R\…) мог бы создать любой пользователь и подложить свой wfreerdp.exe.
    #[cfg(debug_assertions)]
    {
        clean(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources").join(rel))
    }
    #[cfg(not(debug_assertions))]
    {
        // Запасной путь — папка программы, но не текущий каталог: относительный путь
        // разрешился бы от CWD, куда можно подложить свой wfreerdp.exe
        let base = app
            .path()
            .resource_dir()
            .ok()
            .or_else(|| std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())));
        match base {
            Some(d) => clean(d.join("resources").join(rel)),
            // Папку программы определить не удалось — несуществующий путь: запуск
            // упадёт с понятной ошибкой, а не найдёт чужой файл в CWD
            None => PathBuf::new(),
        }
    }
}

fn cleanup_stale_files() {
    if let Ok(rd) = std::fs::read_dir(std::env::temp_dir()) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if n.starts_with("connmgr-") && (n.ends_with(".pw") || n.ends_with(".log")) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}


/// Сохранить текстовый файл (экспорт) в «Загрузки», не перезаписывая существующие.
#[tauri::command]
fn save_download(app: AppHandle, name: String, text: String) -> Result<String, String> {
    let dir = app.path().download_dir().map_err(|e| e.to_string())?;
    let name: String = name.chars().map(|c| if r#"<>:"/\|?*"#.contains(c) || c.is_control() { '_' } else { c }).collect();
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{}", e)),
        _ => (name.clone(), String::new()),
    };
    let mut path = dir.join(&name);
    let mut n = 1;
    while path.exists() {
        path = dir.join(format!("{} ({}){}", stem, n, ext));
        n += 1;
    }
    std::fs::write(&path, text).map_err(|e| format!("Не удалось сохранить файл: {}", e))?;
    Ok(path.display().to_string())
}

/// Зашифрованный экспорт с логинами и паролями в «Загрузки».
#[tauri::command]
async fn export_encrypted(
    app: AppHandle,
    vault: State<'_, Vault>,
    file: serde_json::Value,
    ids: Vec<String>,
    password: String,
    name: String,
) -> Result<String, String> {
    let text = transfer::export(&vault, file, ids, &password).await?;
    save_download(app, name, text)
}

/// Расшифровать файл зашифрованного экспорта (для импорта).
#[tauri::command]
async fn import_encrypted(text: String, password: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || transfer::open(&text, &password))
        .await
        .map_err(|e| e.to_string())?
}

/// Время без ввода с клавиатуры/мыши во всей системе (для автоблокировки).
#[tauri::command]
fn idle_ms() -> u64 {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
        let mut li = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
        if GetLastInputInfo(&mut li).as_bool() {
            let now = windows::Win32::System::SystemInformation::GetTickCount();
            return now.wrapping_sub(li.dwTime) as u64;
        }
    }
    0
}

// ---------- Веб-вкладки ----------

#[tauri::command]
fn web_open(app: AppHandle, label: String, url: String, x: f64, y: f64, w: f64, h: f64, unsafe_tls: bool) -> Result<(), String> {
    web::open(&app, label, url, x, y, w, h, unsafe_tls)
}

#[tauri::command]
fn web_place(app: AppHandle, label: String, x: f64, y: f64, w: f64, h: f64, visible: bool) -> Result<(), String> {
    web::place(&app, &label, x, y, w, h, visible)
}

#[tauri::command]
fn web_close(app: AppHandle, label: String) {
    web::close(&app, &label)
}

#[tauri::command]
fn web_nav(app: AppHandle, label: String, op: String) -> Result<(), String> {
    web::nav(&app, &label, &op)
}

#[tauri::command]
fn web_focus(app: AppHandle, label: String) -> Result<(), String> {
    web::focus(&app, &label)
}

// ---------- SFTP ----------

#[tauri::command]
async fn sftp_list(sessions: State<'_, Sessions>, id: u32, path: String) -> Result<sessions::SftpListing, String> {
    sessions::sftp_list(&sessions, id, &path).await
}

/// Скачать файл в папку «Загрузки». Возвращает локальный путь.
#[tauri::command]
async fn sftp_download(app: AppHandle, sessions: State<'_, Sessions>, id: u32, path: String) -> Result<String, String> {
    let dir = app.path().download_dir().map_err(|e| e.to_string())?;
    let p = sessions::sftp_download(&sessions, id, &path, &dir).await?;
    Ok(p.display().to_string())
}

/// Загрузка файла кусками: тело запроса — содержимое среза, заголовки x-sid, x-path
/// (urlencoded) и x-offset. Интерфейс шлёт файл по частям, а не целиком в памяти webview.
#[tauri::command]
async fn sftp_upload_chunk(sessions: State<'_, Sessions>, request: tauri::ipc::Request<'_>) -> Result<(), String> {
    let tauri::ipc::InvokeBody::Raw(data) = request.body() else {
        return Err("Ожидалось содержимое файла".into());
    };
    let h = |k: &str| request.headers().get(k).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let id: u32 = h("x-sid").parse().map_err(|_| "Нет id сеанса")?;
    let path = urlencoding_decode(&h("x-path"));
    if path.is_empty() {
        return Err("Не указан путь".into());
    }
    let offset: u64 = h("x-offset").parse().map_err(|_| "Нет смещения куска")?;
    sessions::sftp_upload_chunk(&sessions, id, &path, offset, data).await
}

fn urlencoding_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[tauri::command]
async fn sftp_op(sessions: State<'_, Sessions>, id: u32, op: String, path: String, to: Option<String>) -> Result<(), String> {
    sessions::sftp_op(&sessions, id, &op, &path, to.as_deref().unwrap_or("")).await
}

/// Папка внешних инструментов (WinBox) и HTTP-клиент для их загрузки
pub struct Tools {
    dir: PathBuf,
    http: reqwest::Client,
    /// Запущенные во всплывающих окнах программы: метка окна → сигнал остановки
    runs: std::sync::Mutex<std::collections::HashMap<String, tokio::sync::oneshot::Sender<()>>>,
}

/// Запустить внешний инструмент для подключения (подстановки — в tools.rs).
#[tauri::command]
async fn tool_run(
    vault: State<'_, Vault>,
    tools: State<'_, Tools>,
    item_id: String,
    command: String,
    args: String,
) -> Result<Option<String>, String> {
    let mut p = conn::from_vault(&vault, &item_id).await?;
    // WinBox для SSH/Telnet-подключения с отметкой «Это MikroTik»: порт WinBox, а не SSH
    if command.eq_ignore_ascii_case("winbox") && p.protocol != "winbox" {
        p.port = p.opt("winboxport").parse().ok();
    }
    tools::run(&tools.dir, &command, &args, &p)
}

/// Выполнить инструмент с выводом в окно приложения (вызывается из самого окна).
#[tauri::command]
async fn tool_exec(
    window: tauri::Window,
    vault: State<'_, Vault>,
    tools: State<'_, Tools>,
    item_id: String,
    command: String,
    args: String,
    on_data: tauri::ipc::Channel<String>,
) -> Result<Option<i32>, String> {
    let p = conn::from_vault(&vault, &item_id).await?;
    let (args, clip) = tools::prepare(&args, &p);
    let exe = tools::resolve(&tools.dir, &command, &p)?;
    if clip {
        clip::set(&p.password, Some(tools::PW_CLIP_SECS), true)?;
        let _ = on_data.send(format!(
            "Пароль скопирован в буфер обмена (очистится через {} с)\n\n",
            tools::PW_CLIP_SECS
        ));
    }
    let label = window.label().to_string();
    let (tx, rx) = tokio::sync::oneshot::channel();
    // Прежний запуск в этом окне (перезапуск) останавливается: его отправитель закрывается
    tools.runs.lock().unwrap().insert(label.clone(), tx);
    let r = tools::exec(&exe, &args, |s| { let _ = on_data.send(s); }, rx).await;
    let mut runs = tools.runs.lock().unwrap();
    if runs.get(&label).is_some_and(|t| t.is_closed()) {
        runs.remove(&label);
    }
    r
}

#[tauri::command]
fn tool_stop(window: tauri::Window, tools: State<'_, Tools>) {
    if let Some(tx) = tools.runs.lock().unwrap().remove(window.label()) {
        let _ = tx.send(());
    }
}

#[tauri::command]
async fn winbox_status(tools: State<'_, Tools>) -> Result<tools::WinboxStatus, String> {
    Ok(tools::status(&tools.http, &tools.dir).await)
}

/// Установить/обновить WinBox (только после подтверждения пользователя в интерфейсе).
#[tauri::command]
async fn winbox_install(tools: State<'_, Tools>, version: String) -> Result<(), String> {
    std::fs::create_dir_all(&tools.dir).map_err(|e| e.to_string())?;
    tools::install(&tools.http, &tools.dir, &version).await
}

/// Версия встроенного FreeRDP и последняя на GitHub (уведомление об обновлении).
#[tauri::command]
async fn freerdp_status(tools: State<'_, Tools>) -> Result<tools::FreerdpStatus, String> {
    let dir = rdp::FREERDP_EXE.get().and_then(|e| e.parent().map(|p| p.to_path_buf()));
    Ok(tools::freerdp_status(&tools.http, dir.as_deref()).await)
}

/// Обновление FreeRDP одной кнопкой: архив с GitHub-релиза, SHA-256, проверка запуском, замена.
#[tauri::command]
async fn freerdp_update(app: AppHandle, tools: State<'_, Tools>) -> Result<tools::FreerdpUpdateResult, String> {
    let dir = rdp::FREERDP_EXE.get().and_then(|e| e.parent().map(|p| p.to_path_buf())).ok_or("FreeRDP не найден")?;
    let report = move |phase: &str, percent: u8| {
        use tauri::Emitter;
        let _ = app.emit("freerdp-update-progress", serde_json::json!({ "phase": phase, "percent": percent }));
    };
    tools::freerdp_update(&report, &tools.http, &dir).await
}

/// Версия приложения и последний релиз на GitHub (уведомление об обновлении).
#[tauri::command]
async fn app_update_status(tools: State<'_, Tools>) -> Result<tools::AppUpdateStatus, String> {
    Ok(tools::app_update_status(&tools.http).await)
}

/// Обновление приложения одной кнопкой: установщик с GitHub-релиза, SHA-256, запуск.
#[tauri::command]
async fn app_update_install(app: AppHandle, tools: State<'_, Tools>) -> Result<tools::AppUpdateResult, String> {
    let report = move |phase: &str, percent: u8| {
        use tauri::Emitter;
        let _ = app.emit("app-update-progress", serde_json::json!({ "phase": phase, "percent": percent }));
    };
    tools::app_update_install(&report, &tools.http).await
}

/// Проверка доступности хостов (индикатор в дереве).
#[tauri::command]
async fn probe_hosts(targets: Vec<net::Target>, timeout_ms: u64, parallel: usize) -> Vec<net::Reach> {
    net::probe(targets, timeout_ms, parallel).await
}

/// Файл подключений mRemoteNG по умолчанию (%APPDATA%\mRemoteNG\confCons.xml), если он есть.
#[tauri::command]
fn mremoteng_default_file() -> Option<String> {
    let p = std::path::PathBuf::from(std::env::var_os("APPDATA")?).join("mRemoteNG").join("confCons.xml");
    p.is_file().then(|| p.to_string_lossy().into_owned())
}

/// Прочитать и разобрать файл mRemoteNG по пути.
#[tauri::command]
async fn import_mremoteng_file(path: String, password: Option<String>) -> Result<mremoteng::Import, String> {
    // Разбор гоняет KDF по файлу — синхронная команда выполнялась бы на главном потоке
    tauri::async_runtime::spawn_blocking(move || {
        let xml = std::fs::read_to_string(&path).map_err(|e| format!("Не удалось прочитать {}: {}", path, e))?;
        mremoteng::parse(&xml, password.as_deref())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Разобрать файлы Terminals (тексты Terminals.config, Favorites.xml, Credentials.xml; любой может быть пустым).
#[tauri::command]
async fn import_terminals(
    config: String,
    favorites: String,
    credentials: String,
    password: Option<String>,
) -> Result<mremoteng::Import, String> {
    tauri::async_runtime::spawn_blocking(move || terminals::parse(&config, &favorites, &credentials, password.as_deref()))
        .await
        .map_err(|e| e.to_string())?
}

/// Папка данных Terminals по умолчанию (если найдена)
#[tauri::command]
fn terminals_default_dir() -> Option<String> {
    terminals::default_dir().map(|d| d.display().to_string())
}

/// Разобрать файлы Terminals из папки
#[tauri::command]
async fn import_terminals_dir(dir: String, password: Option<String>) -> Result<mremoteng::Import, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let d = std::path::Path::new(&dir);
        let read = |f: &str| std::fs::read_to_string(d.join(f)).unwrap_or_default();
        terminals::parse(&read("Terminals.config"), &read("Favorites.xml"), &read("Credentials.xml"), password.as_deref())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Разобрать confCons.xml mRemoteNG (записи создаёт интерфейс).
#[tauri::command]
async fn import_mremoteng(xml: String, password: Option<String>) -> Result<mremoteng::Import, String> {
    tauri::async_runtime::spawn_blocking(move || mremoteng::parse(&xml, password.as_deref()))
        .await
        .map_err(|e| e.to_string())?
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        // Второй экземпляр не запускается (конкурентная перезапись local vault) — показываем открытое окно
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            // get_window: дочерний web-view делает get_webview_window("main") = None
            if let Some(w) = app.get_window("main") {
                let _ = w.show();
                let _ = w.unminimize();
                let _ = w.set_focus();
            }
        }))
        .manage(Sessions::default())
        .manage(rdp::Rdp::default())
        .setup(|app| {
            let handle = app.handle();
            let _ = rdp::FREERDP_EXE.set(locate(handle, r"freerdp\wfreerdp.exe"));
            let dir = clean(
                handle
                    .path()
                    .app_data_dir()
                    .unwrap_or_else(|_| std::env::temp_dir().join("connmgr")),
            );
            let _ = std::fs::create_dir_all(&dir);
            // Состояния ДО любого IPC: создание web-view прокачивает главный цикл,
            // и интерфейс успевает позвать vault_status раньше конца setup
            app.manage(Vault::new(dir.join("vault")));
            app.manage(Tools {
                dir: dir.join("tools"),
                http: reqwest::Client::builder()
                    .user_agent("RDPMgrCoffee")
                    .timeout(std::time::Duration::from_secs(120))
                    .build()
                    .unwrap_or_default(),
                runs: Default::default(),
            });
            // Маркер «в буфере наш секрет» + очистка после падения/выхода прошлого процесса
            clip::init(&dir);
            clip::startup_cleanup();
            *app.state::<Sessions>().known_hosts.lock().unwrap() = dir.join("known_hosts");
            // Предсозданный web-view для веб-вкладок (создание контроллера на живом приложении виснет)
            web::init(handle);
            cleanup_stale_files();
            Ok(())
        })
        .on_window_event(|w, e| match e {
            // Окна инструментов: закрытие останавливает запущенную программу
            tauri::WindowEvent::Destroyed if w.label() != "main" => {
                w.app_handle().state::<Tools>().runs.lock().unwrap().remove(w.label());
            }
            tauri::WindowEvent::Destroyed => {
                let app = w.app_handle();
                // Выход программы не должен оставлять пароль в буфере до истечения TTL
                clip::clear_if_secret();
                app.state::<Sessions>().close_all();
                rdp::close_all(app);
                for (label, win) in app.webview_windows() {
                    if label != "main" {
                        let _ = win.destroy();
                    }
                }
            }
            tauri::WindowEvent::Moved(_) | tauri::WindowEvent::Resized(_) if w.label() == "main" => {
                crate::autofill::close_popup(w.app_handle());
                rdp::reposition_all(w.app_handle())
            }
            // Список автозаполнения не должен висеть поверх чужих программ
            tauri::WindowEvent::Focused(false) if w.label() == "main" => {
                crate::autofill::close_popup(w.app_handle());
            }
            _ => {}
        })
        .invoke_handler(tauri::generate_handler![
            vault_status,
            vault_login,
            vault_login_2fa,
            vault_login_new_device,
            vault_send_email_code,
            vault_unlock,
            vault_create_local,
            vault_change_local_password,
            vault_local_backup,
            vault_local_restore,
            vault_lock,
            vault_logout,
            vault_sync,
            vault_view,
            item_secret,
            item_save,
            item_move,
            item_delete,
            folder_save,
            folder_delete,
            generate_password,
            item_copy,
            clipboard_set,
            clipboard_get,
            session_open,
            session_input,
            session_input_bytes,
            session_resize,
            session_close,
            rdp_place,
            rdp_detach,
            rdp_attach,
            prompt_answer,
            serial_ports,
            import_mremoteng,
            import_terminals,
            terminals_default_dir,
            import_terminals_dir,
            mremoteng_default_file,
            probe_hosts,
            tool_run,
            save_download,
            web_open,
            af_palette,
            web_cert_policy,
            web_place,
            web_close,
            web_nav,
            web_focus,
            idle_ms,
            export_encrypted,
            import_encrypted,
            tool_exec,
            tool_stop,
            sftp_list,
            sftp_download,
            sftp_upload_chunk,
            sftp_op,
            winbox_status,
            freerdp_status,
            freerdp_update,
            app_update_status,
            app_update_install,
            winbox_install,
            import_mremoteng_file,
            legacy_hint
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    #[test]
    fn urldecode() {
        assert_eq!(super::urlencoding_decode("%2Fhome%2F%D1%84%20x"), "/home/ф x");
        assert_eq!(super::urlencoding_decode("a%2"), "a%2");
    }
}
