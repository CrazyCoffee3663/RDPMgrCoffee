<script lang="ts">
  import { app, applyTheme, findTheme } from "./state.svelte";
  import { PRESETS, newThemeId, type CustomTheme } from "./themes";
  import { createRootFolder, migrateToRoot, needsMigration, tidyGateways, exportAll, checkWinbox, checkFreerdp, updateFreerdp, installWinbox, newerVersion, checkAppUpdate, updateApp } from "./actions";
  import { DEFAULT_TOOLS, type Tool } from "./state.svelte";
  import { api, errText, PROTOCOLS, PROTOCOL_LABEL } from "./api";
  import Icon from "./Icon.svelte";

  let { onclose }: { onclose: () => void } = $props();

  const s = app.settings;
  function changed() {
    app.saveSettings();
  }

  // Рабочая папка: выбор из существующих папок верхнего уровня или новое имя
  const topFolders = $derived(
    app.view.folders.map((f) => f.name).filter((n) => !n.includes("/")).sort((a, b) => a.localeCompare(b, "ru")),
  );
  let rootChoice = $state(s.rootFolder ? (app.view.folders.some((f) => f.name === s.rootFolder) ? s.rootFolder : "__new") : "");
  let newRoot = $state(s.rootFolder && !app.view.folders.some((f) => f.name === s.rootFolder) ? s.rootFolder : "Подключения");

  // ---- Локальное хранилище ----
  let pwOpen = $state(false);
  let pwOld = $state("");
  let pwNew = $state("");
  let pwNew2 = $state("");
  let pwBusy = $state(false);
  async function changePw() {
    pwBusy = true;
    try {
      await api.changeLocalPassword(pwOld, pwNew);
      app.toast("Мастер-пароль изменён. Сделайте новую резервную копию — старые открываются старым паролем.");
      pwOpen = false;
    } catch (e) {
      app.toast(errText(e), true);
    } finally {
      pwOld = pwNew = pwNew2 = "";
      pwBusy = false;
    }
  }
  async function backup() {
    try {
      const p = await api.localBackup();
      app.toast("Резервная копия сохранена");
      api.reveal(p).catch(() => {});
    } catch (e) {
      app.toast(errText(e), true);
    }
  }

  // ---- FreeRDP ----
  let fr = $state<{ installed: string | null; latest: string | null } | null>(null);
  let frBusy = $state(false);
  async function frCheck() {
    frBusy = true;
    fr = (await checkFreerdp(true)) ?? null;
    frBusy = false;
  }
  async function frUpdate() {
    frBusy = true;
    if (await updateFreerdp(fr?.latest ?? undefined)) fr = (await checkFreerdp(true)) ?? null;
    frBusy = false;
  }

  // ---- Обновление приложения ----
  let au = $state<{ current: string; latest: string | null } | null>(null);
  let auBusy = $state(false);
  async function auCheck() {
    auBusy = true;
    au = (await checkAppUpdate(true)) ?? null;
    auBusy = false;
  }
  async function auUpdate() {
    auBusy = true;
    await updateApp();
    auBusy = false;
  }

  // ---- Переход из popup обновления: раскрыть «Расширенные», проверить и подсветить строку ----
  let advOpen = $state(false);
  let flash = $state<string | null>(null);
  $effect(() => {
    const f = app.settingsFocus;
    if (!f) return;
    app.settingsFocus = null;
    advOpen = true;
    if (f === "app") auCheck();
    else if (f === "freerdp") frCheck();
    else wbCheck();
    const id = "upd-" + f;
    setTimeout(() => {
      document.getElementById(id)?.scrollIntoView({ block: "center", behavior: "smooth" });
      flash = id;
      setTimeout(() => (flash = null), 1800);
    }, 80);
  });

  // ---- Внешние инструменты и WinBox ----
  let wb = $state<{ installed: string | null; latest: string | null; path: string } | null>(null);
  let wbBusy = $state(false);
  async function wbCheck() {
    wbBusy = true;
    wb = (await checkWinbox(true)) ?? null;
    wbBusy = false;
  }
  async function wbInstall() {
    if (!wb?.latest) return;
    wbBusy = true;
    if (await installWinbox(wb.latest, !!wb.installed)) await wbCheck();
    wbBusy = false;
  }
  function addTool() {
    s.tools = [...s.tools, { id: "t" + Date.now().toString(36), name: "Новый инструмент", command: "", args: "%HOST%", protocols: [] }];
    changed();
  }
  function delTool(t: Tool) {
    s.tools = s.tools.filter((x) => x.id !== t.id);
    changed();
  }
  function toggleProto(t: Tool, p: string) {
    t.protocols = t.protocols.includes(p) ? t.protocols.filter((x) => x !== p) : [...t.protocols, p];
    changed();
  }

  // ---- Темы ----
  const STOCK: [string, string, string, string, string][] = [
    ["system", "Как в системе", "linear-gradient(135deg,#f5f6f8 50%,#15171c 50%)", "#ffffff", "#4f8cff"],
    ["dark", "Тёмная", "#15171c", "#1c1f26", "#4f8cff"],
    ["light", "Светлая", "#f5f6f8", "#ffffff", "#2563eb"],
  ];
  const cur = $derived(findTheme(s.theme));
  let draft = $state<CustomTheme | null>(null);
  const isCustom = (id: string) => s.customThemes.some((t) => t.id === id);

  function pick(id: string) {
    draft = null;
    s.theme = id;
    changed();
  }
  /** Открыть редактор: своя тема — правим её, готовая — правим копию */
  function edit(t: CustomTheme | null | undefined) {
    const base: CustomTheme = t ?? findTheme("midnight")!;
    draft =
      t && isCustom(t.id)
        ? { ...t }
        : { ...base, id: newThemeId(), name: t ? `${t.name} (моя)` : "Моя тема" };
  }
  // Предпросмотр на лету
  $effect(() => {
    if (draft) applyTheme(s.theme, { ...draft });
  });
  function cancelEdit() {
    draft = null;
    applyTheme(s.theme);
  }
  function saveDraft() {
    if (!draft) return;
    const t = { ...draft, name: draft.name.trim() };
    s.customThemes = isCustom(t.id) ? s.customThemes.map((x) => (x.id === t.id ? t : x)) : [...s.customThemes, t];
    draft = null;
    pick(t.id);
  }
  function removeDraft() {
    if (!draft) return;
    const id = draft.id;
    s.customThemes = s.customThemes.filter((x) => x.id !== id);
    draft = null;
    pick(s.theme === id ? "dark" : s.theme);
  }

  async function applyRoot() {
    s.rootFolder = rootChoice === "__new" ? newRoot.trim() : rootChoice;
    changed();
    if (s.rootFolder) await createRootFolder();
  }
</script>

<div class="backdrop" role="presentation" onmousedown={(e) => e.target === e.currentTarget && (cancelEdit(), onclose())}>
  <div class="dialog" role="dialog" aria-label="Настройки">
    <header>
      <span>Настройки</span>
      <button class="icon-btn" onclick={() => (cancelEdit(), onclose())}><Icon name="x" /></button>
    </header>
    <div class="body">
      <div class="sect">Обучение</div>
      <div class="acc">
        <span class="hint">Короткий тур по возможностям и настройкам программы.</span>
        <button class="btn" onclick={() => (onclose(), (app.tourOpen = true))}>
          <Icon name="play" size={14} /> Пройти обучение
        </button>
      </div>

      <div class="sect">Рабочая папка</div>
      <p class="hint">
        Менеджер показывает только записи из этой папки и вложенных в неё. Остальное хранилище (личные логины, карты
        и т.п.) не попадает в дерево, поиск и списки выбора. Новые записи создаются внутри неё.
      </p>
      <div class="row">
        <span>Папка</span>
        <select bind:value={rootChoice}>
          <option value="">Всё хранилище (без изоляции)</option>
          {#each topFolders as n}<option value={n}>{n}</option>{/each}
          <option value="__new">Создать новую…</option>
        </select>
      </div>
      {#if rootChoice === "__new"}
        <label class="row"><span>Имя новой папки</span><input bind:value={newRoot} /></label>
      {/if}
      <div class="row">
        <span class="faint">Сейчас: {s.rootFolder || "всё хранилище"}</span>
        <button
          class="btn primary"
          onclick={applyRoot}
          disabled={(rootChoice === "__new" ? newRoot.trim() : rootChoice) === s.rootFolder || (rootChoice === "__new" && !newRoot.trim())}
          >Применить</button
        >
      </div>
      {#if needsMigration()}
        <div class="migrate">
          <Icon name="alert" size={16} />
          <span>
            Вне рабочей папки найдено записей: <b>{needsMigration()}</b>. Их можно перенести вместе с
            учётками и шлюзами, на которые они ссылаются.
          </span>
          <button class="btn" onclick={() => (onclose(), migrateToRoot())}>Перенести</button>
        </div>
      {/if}

      <div class="sect">Импорт и экспорт</div>
      <div class="acc">
        <span class="hint"
          >Из mRemoteNG (confCons.xml), Terminals (Favorites.xml, Credentials.xml, Terminals.config) или файла
          экспорта RDPMgrCoffee (.json — без паролей, .rdpexport — зашифрованный, с паролями).</span
        >
        <button class="btn" onclick={() => (onclose(), (app.importOpen = true))}>
          <Icon name="download" size={14} /> Импорт…
        </button>
      </div>
      <div class="acc">
        <span class="hint"
          >Все подключения в «Загрузки»: без логинов и паролей (.json — можно передавать коллегам) или полностью, с
          паролями и заметками, в файл, зашифрованный вашим паролем (.rdpexport — для переноса в другое хранилище).
          Папку или выбранные записи можно выгрузить из их меню (правый клик).</span
        >
        <button class="btn" onclick={() => exportAll()} disabled={!app.connections.length}>
          <Icon name="download" size={14} /> Экспорт…
        </button>
      </div>

      <div class="sect">RD-шлюзы</div>
      <div class="acc">
        <span class="hint">Объединить одинаковые шлюзы и сложить все в папку «RDG» (скрыта в дереве).</span>
        <button class="btn" onclick={() => (onclose(), tidyGateways())}>Навести порядок</button>
      </div>

      <div class="sect">Внешний вид</div>
      <div class="themes">
        {#each STOCK as [id, label, bg, panel, accent]}
          <button class="sw" class:on={s.theme === id} onclick={() => pick(id)}>
            <span class="pv" style="background:{bg}"><i style="background:{panel}"></i><b style="background:{accent}"></b></span>
            {label}
          </button>
        {/each}
        {#each [...PRESETS, ...s.customThemes] as t (t.id)}
          <button class="sw" class:on={s.theme === t.id} onclick={() => pick(t.id)} ondblclick={() => edit(t)} title="Двойной клик — изменить">
            <span class="pv" style="background:{t.gradient ? `linear-gradient(${t.angle}deg, ${t.g1}, ${t.g2})` : t.bg}"
              ><i style="background:{t.panel}"></i><b style="background:{t.accent}"></b></span>
            {t.name}
          </button>
        {/each}
        <button class="sw add" onclick={() => edit(null)} title="Новая тема"><span class="pv"><Icon name="plus" size={16} /></span>Своя</button>
      </div>
      {#if !draft && cur}
        <div class="row">
          <span class="faint">{isCustom(cur.id) ? "Своя тема" : "Готовая тема — изменения сохранятся как новая"}</span>
          <button class="btn" onclick={() => edit(cur)}><Icon name="edit" size={14} /> Настроить</button>
        </div>
      {/if}

      {#if draft}
        <div class="editor">
          <label class="row"><span>Название</span><input bind:value={draft.name} /></label>
          <label class="row">
            <span>Основа</span>
            <select bind:value={draft.base}>
              <option value="dark">Тёмная</option>
              <option value="light">Светлая</option>
            </select>
          </label>
          <div class="colors">
            <label><input type="color" bind:value={draft.bg} /> Фон</label>
            <label><input type="color" bind:value={draft.panel} /> Панели</label>
            <label><input type="color" bind:value={draft.text} /> Текст</label>
            <label><input type="color" bind:value={draft.accent} /> Акцент</label>
          </div>
          <label class="chk"><input type="checkbox" bind:checked={draft.gradient} /> Градиент фона</label>
          {#if draft.gradient}
            <div class="colors">
              <label><input type="color" bind:value={draft.g1} /> Начало</label>
              <label><input type="color" bind:value={draft.g2} /> Конец</label>
              <label class="angle">
                <input type="range" min="0" max="360" step="5" bind:value={draft.angle} />
                {draft.angle}°
              </label>
            </div>
          {/if}
          <div class="eactions">
            {#if isCustom(draft.id)}
              <button class="btn danger" onclick={removeDraft}><Icon name="trash" size={14} /> Удалить</button>
            {/if}
            <span class="sp"></span>
            <button class="btn" onclick={cancelEdit}>Отмена</button>
            <button class="btn primary" onclick={saveDraft} disabled={!draft.name.trim()}>Сохранить</button>
          </div>
        </div>
      {/if}

      <details class="adv" bind:open={advOpen}>
        <summary>Расширенные</summary>
        <div class="sect">Безопасность</div>
        <label class="row">
          <span>Блокировать хранилище при бездействии, мин <small>(0 — никогда)</small></span>
          <input type="number" min="0" max="1440" bind:value={s.autoLockMinutes} onchange={changed} />
        </label>
        <label class="row">
          <span>Очищать скопированный пароль через, сек <small>(0 — не очищать)</small></span>
          <input type="number" min="0" max="600" bind:value={s.clipboardClearSeconds} onchange={changed} />
        </label>
        <label class="row">
          <span
            >Журнал RDP для диагностики
            <small
              >(этапы подключения FreeRDP в %TEMP%\connmgr-rdp-last.log — там адреса серверов и логины; включайте только
              для поиска проблем)</small
            ></span
          >
          <span><input type="checkbox" bind:checked={s.rdpLog} onchange={changed} /></span>
        </label>

        <div class="row" id="upd-app" class:flash={flash === "upd-app"}>
          <span
            >Приложение: <b>{au?.current ?? "?"}</b>{#if au}, последняя: <b>{au.latest ?? "не удалось узнать"}</b>{/if}
            <small>(установщик с GitHub, проверка SHA-256)</small></span
          >
          <span class="btns">
            <button class="btn" onclick={auCheck} disabled={auBusy}>Проверить</button>
            <button class="btn" onclick={auUpdate} disabled={auBusy || !!app.appUpdating}>Обновить</button>
          </span>
        </div>
        {#if app.appUpdating}
          <div class="row">
            <span>
              {#if app.appUpdating.phase === "download"}Загрузка установщика… {app.appUpdating.percent}%{:else if app.appUpdating.phase === "install"}Проверка и запуск установщика…{:else}Обновление приложения…{/if}
            </span>
          </div>
        {/if}
        <label class="row">
          <span>Проверять выход новых версий приложения <small>(раз в сутки, только уведомление)</small></span>
          <span><input type="checkbox" bind:checked={s.appAutoCheck} onchange={changed} /></span>
        </label>

        <div class="row" id="upd-freerdp" class:flash={flash === "upd-freerdp"}>
          <span
            >FreeRDP: <b>{fr?.installed ?? "?"}</b>{#if fr}, последняя: <b>{fr.latest ?? "не удалось узнать"}</b>{/if}
            <small>(обновления FreeRDP закрывают уязвимости RDP-клиента — важно для безопасности)</small></span
          >
          <span class="btns">
            <button class="btn" onclick={frCheck} disabled={frBusy}>Проверить</button>
            <button class="btn" onclick={frUpdate} disabled={frBusy || !!app.freerdpUpdating}>Обновить</button>
          </span>
        </div>
        {#if app.freerdpUpdating}
          <div class="row">
            <span>
              {#if app.freerdpUpdating.phase === "download"}Загрузка обновления… {app.freerdpUpdating.percent}%{:else if app.freerdpUpdating.phase === "install"}Проверка и установка…{:else}Обновление FreeRDP…{/if}
            </span>
          </div>
        {/if}
        <label class="row">
          <span>Проверять выход новых версий FreeRDP <small>(раз в сутки, только уведомление)</small></span>
          <span><input type="checkbox" bind:checked={s.freerdpAutoCheck} onchange={changed} /></span>
        </label>

        <div class="sect">Синхронизация</div>
        <label class="row">
          <span>Проверять изменения на сервере каждые, мин</span>
          <input type="number" min="1" max="120" bind:value={s.syncMinutes} onchange={changed} />
        </label>

        <div class="sect">WinBox</div>
        <div class="row" id="upd-winbox" class:flash={flash === "upd-winbox"}>
          <span>
            {#if wb}
              Установлен: <b>{wb.installed ?? "нет"}</b>, последняя: <b>{wb.latest ?? "не удалось узнать"}</b>
            {:else}
              Скачивается с download.mikrotik.com при первом запуске (с вашего согласия)
            {/if}
          </span>
          <span class="btns">
            <button class="btn" onclick={wbCheck} disabled={wbBusy}>Проверить</button>
            {#if wb?.latest && (!wb.installed || wb.installed === "?" || newerVersion(wb.latest, wb.installed))}
              <button class="btn primary" onclick={wbInstall} disabled={wbBusy}>{wb.installed ? "Обновить" : "Установить"}</button>
            {/if}
          </span>
        </div>
        <label class="row">
          <span>Проверять обновления WinBox <small>(раз в сутки, установка — только после подтверждения)</small></span>
          <span><input type="checkbox" bind:checked={s.winboxAutoCheck} onchange={changed} /></span>
        </label>

        <div class="sect">Терминал и панели</div>
        <label class="row">
          <span>Размер шрифта терминала</span>
          <input type="number" min="8" max="32" bind:value={s.termFontSize} onchange={changed} />
        </label>
        <label class="row">
          <span>Шрифт терминала</span>
          <input bind:value={s.termFontFamily} onchange={changed} />
        </label>
        <label class="row">
          <span>Ширина панели подключений</span>
          <input type="number" min="220" max="600" step="10" bind:value={s.sidebarWidth} onchange={changed} />
        </label>

        <label class="row">
          <span>Подпись с логином у подключений</span>
          <span><input type="checkbox" bind:checked={s.showLogin} onchange={changed} /></span>
        </label>

        <div class="sect">Веб-вкладки</div>
        <p class="hint">
          Встроенные страницы (роутеры, камеры, панели). По умолчанию невалидные и самоподписанные сертификаты
          отклоняются. Включайте только для доверенных внутренних адресов.
        </p>
        <label class="row">
          <span>Открывать небезопасные ссылки <small>(принимать невалидные сертификаты)</small></span>
          <span><input type="checkbox" bind:checked={s.webUnsafe} onchange={changed} /></span>
        </label>
        <label class="row stack">
          <span>Исключения сертификатов по хостам <small>(только для проверенных источников)</small></span>
          <textarea rows="4" bind:value={s.webUnsafeHosts} onchange={changed} placeholder={"# комментарий отдельной строкой\n10.1.2.1 # proxmox\nproxmox.local"}></textarea>
        </label>
        <p class="hint">
          По одному хосту или IP в строке, без схемы и порта. Строка, начинающаяся с <b>#</b>, и текст
          после <b>#</b> — комментарий (например, имя сервера). Для этих адресов предупреждение
          «Ваше подключение не является закрытым» не показывается (например, самоподписанный
          сертификат Proxmox). Только для проверенных внутренних источников: подмена сертификата
          на этих хостах обнаружена не будет. Хост можно добавить и из свойств веб-подключения —
          галочка «Не проверять сертификат этого адреса».
        </p>

        <div class="sect">Индикатор доступности</div>
        <p class="hint">
          Точка у подключения: <b class="c-ok">зелёная</b> — подключено, <b class="c-warn">жёлтая</b> — хост отвечает,
          <b class="c-bad">красная</b> — нет ответа. Проверка — короткое соединение, в котором сервер должен ответить по своему протоколу (RDP, SSH, TLS шлюза), без входа.
        </p>
        <label class="row">
          <span>Проверять доступность хостов</span>
          <span><input type="checkbox" bind:checked={s.probeEnabled} onchange={changed} /></span>
        </label>
        {#if s.probeEnabled}
          <label class="row">
            <span>Интервал проверки, мин</span>
            <input type="number" min="0.5" max="60" step="0.5" bind:value={s.probeMinutes} onchange={changed} />
          </label>
          <label class="row">
            <span>Ожидание ответа, мс</span>
            <input type="number" min="200" max="10000" step="100" bind:value={s.probeTimeoutMs} onchange={changed} />
          </label>
          <label class="row">
            <span>Проверок одновременно</span>
            <input type="number" min="1" max="64" bind:value={s.probeParallel} onchange={changed} />
          </label>
          <label class="row">
            <span>Только подключения в раскрытых папках</span>
            <span><input type="checkbox" bind:checked={s.probeVisibleOnly} onchange={changed} /></span>
          </label>
          <label class="row">
            <span>Для подключений через RD-шлюз проверять шлюз <small>(иначе не проверять)</small></span>
            <span><input type="checkbox" bind:checked={s.probeViaGateway} onchange={changed} /></span>
          </label>
        {/if}

        <div class="sect">Внешние инструменты</div>
        <p class="hint">
          Появляются в меню подключения (правый клик). Подстановки: <code>%HOST%</code> <code>%PORT%</code>
          <code>%ADDR%</code> (хост[:порт])
          <code>%USER%</code> <code>%DOMAIN%</code> <code>%NAME%</code>. Программа:
          путь к exe, <code>winbox</code> — встроенный WinBox, <code>url</code> — открыть ссылку в браузере.
          <br /><code>%PASSWORD%</code> в командную строку не попадает никогда: такой аргумент отбрасывается, а
          пароль копируется в буфер обмена (без журнала Win+V и облачной синхронизации) и стирается через 45 с.
        </p>
        {#each s.tools as t (t.id)}
          <div class="tool">
            <input class="tn" bind:value={t.name} onchange={changed} placeholder="Название" />
            <input class="tc mono" bind:value={t.command} onchange={changed} placeholder="cmd / winbox / url / C:\путь\к.exe" />
            <button class="icon-btn" title="Удалить" onclick={() => delTool(t)}><Icon name="trash" size={14} /></button>
            <input class="ta mono" bind:value={t.args} onchange={changed} placeholder="Аргументы" />
            <div class="tp">
              <label class="chk" title="Вывод программы во всплывающем окне приложения, а не в консоли Windows"
                ><input type="checkbox" bind:checked={t.popup} onchange={changed} />В окне приложения</label
              >
              <span class="faint">·</span>
              {#each PROTOCOLS as p}
                <label class="chk"
                  ><input type="checkbox" checked={!t.protocols.length || t.protocols.includes(p)}
                    onchange={() => (t.protocols.length ? toggleProto(t, p) : ((t.protocols = PROTOCOLS.filter((x) => x !== p)), changed()))}
                  />{PROTOCOL_LABEL[p]}</label
                >
              {/each}
            </div>
          </div>
        {/each}
        <div class="row">
          <button class="btn" onclick={() => ((s.tools = DEFAULT_TOOLS.map((x) => ({ ...x }))), changed())}>Вернуть стандартные</button>
          <button class="btn" onclick={addTool}><Icon name="plus" size={14} /> Добавить</button>
        </div>
      </details>

      <div class="sect">{app.status.local ? "Хранилище" : "Учётная запись"}</div>
      {#if app.status.local}
        <div class="acc">
          <span class="hint"
            >Локальное хранилище на этом компьютере, зашифровано мастер-паролем (AES-256, Argon2id). Резервная копия
            — тот же зашифрованный файл: без мастер-пароля его не прочитать.</span
          >
          <span class="btns">
            <button class="btn" onclick={backup}><Icon name="download" size={14} /> Резервная копия</button>
            <button class="btn" onclick={() => (pwOpen = !pwOpen)}><Icon name="key" size={14} /> Сменить мастер-пароль</button>
          </span>
        </div>
        {#if pwOpen}
          <form class="pwform" onsubmit={(e) => (e.preventDefault(), changePw())}>
            <input type="password" placeholder="Текущий мастер-пароль" bind:value={pwOld} autocomplete="current-password" />
            <input type="password" placeholder="Новый (не короче 12 символов)" bind:value={pwNew} autocomplete="new-password" />
            <input type="password" placeholder="Повторите новый" bind:value={pwNew2} autocomplete="new-password" />
            <button class="btn primary" disabled={pwBusy || !pwOld || pwNew.length < 12 || pwNew !== pwNew2}>
              {pwBusy ? "Смена…" : "Сменить"}
            </button>
          </form>
        {/if}
      {:else}
        <div class="acc">
          <div>
            <div class="selectable">{app.status.email}</div>
            <div class="faint selectable">{app.status.server}</div>
          </div>
          <button class="btn danger" onclick={() => (onclose(), app.logout())}>
            <Icon name="logout" size={14} /> Выйти
          </button>
        </div>
      {/if}
    </div>
  </div>
</div>

<style>
  .backdrop {
    position: fixed;
    inset: 0;
    z-index: 100;
    background: rgba(10, 12, 18, 0.45);
    display: grid;
    place-items: center;
  }
  .dialog {
    width: min(560px, 94vw);
    max-height: 86vh;
    display: flex;
    flex-direction: column;
    background: var(--bg-panel);
    border: 1px solid var(--border);
    border-radius: 12px;
    box-shadow: var(--shadow);
  }
  header {
    display: flex;
    justify-content: space-between;
    align-items: center;
    padding: 12px 12px 12px 20px;
    font-size: 15px;
    font-weight: 600;
    border-bottom: 1px solid var(--border);
  }
  .body {
    overflow: auto;
    padding: 4px 20px 20px;
  }
  .sect {
    margin: 18px 0 8px;
    font-size: 11px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.06em;
    color: var(--text-faint);
  }
  .row {
    display: grid;
    grid-template-columns: 1fr 200px;
    gap: 12px;
    align-items: center;
    padding: 5px 0;
  }
  .row.flash {
    background: var(--accent-soft);
    border-radius: var(--radius-sm);
    box-shadow: 0 0 0 4px var(--accent-soft);
  }
  .row.stack {
    grid-template-columns: 1fr;
  }
  .row.stack textarea {
    width: 100%;
  }
  small {
    color: var(--text-faint);
  }
  .hint {
    margin: 0 0 8px;
    color: var(--text-muted);
    line-height: 1.5;
  }
  .migrate {
    display: flex;
    align-items: center;
    gap: 10px;
    margin-top: 8px;
    padding: 10px 12px;
    border-radius: var(--radius);
    background: var(--accent-soft);
    line-height: 1.4;
  }
  .themes {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(96px, 1fr));
    gap: 8px;
    margin-bottom: 8px;
  }
  .sw {
    display: flex;
    flex-direction: column;
    gap: 5px;
    padding: 6px;
    font-size: 12px;
    color: var(--text-muted);
    border: 1px solid var(--border);
    border-radius: var(--radius);
    text-align: center;
  }
  .sw:hover {
    border-color: var(--border-strong);
  }
  .sw.on {
    border-color: var(--accent);
    color: var(--text);
    box-shadow: 0 0 0 2px var(--accent-soft);
  }
  .pv {
    position: relative;
    display: grid;
    place-items: center;
    height: 42px;
    border-radius: 5px;
    overflow: hidden;
    border: 1px solid var(--border);
    color: var(--text-faint);
  }
  .pv i {
    position: absolute;
    left: 0;
    top: 0;
    bottom: 0;
    width: 30%;
    opacity: 0.85;
  }
  .pv b {
    position: absolute;
    right: 8px;
    bottom: 8px;
    width: 14px;
    height: 14px;
    border-radius: 50%;
  }
  .editor {
    display: flex;
    flex-direction: column;
    gap: 6px;
    padding: 10px 12px;
    margin-bottom: 6px;
    border: 1px solid var(--border);
    border-radius: var(--radius);
    background: var(--bg-sunken);
  }
  .colors {
    display: flex;
    flex-wrap: wrap;
    gap: 6px 16px;
    padding: 4px 0;
  }
  .colors label {
    display: flex;
    align-items: center;
    gap: 6px;
  }
  input[type="color"] {
    width: 34px;
    height: 24px;
    padding: 0;
    border: 1px solid var(--border-strong);
    border-radius: 4px;
    background: none;
    cursor: pointer;
  }
  .angle input {
    width: 120px;
    accent-color: var(--accent);
  }
  .chk {
    display: flex;
    align-items: center;
    gap: 8px;
  }
  .eactions {
    display: flex;
    gap: 8px;
    margin-top: 4px;
  }
  .sp {
    flex: 1;
  }
  .c-ok {
    color: var(--ok);
  }
  .c-warn {
    color: var(--warn);
  }
  .c-bad {
    color: var(--danger);
  }
  .pwform {
    display: flex;
    flex-direction: column;
    gap: 6px;
    margin: 4px 0 8px;
  }
  .pwform button {
    align-self: flex-end;
  }
  .tool {
    display: grid;
    grid-template-columns: 1fr 1.4fr auto;
    gap: 6px;
    padding: 8px;
    margin-bottom: 6px;
    border: 1px solid var(--border);
    border-radius: var(--radius);
  }
  .ta,
  .tp {
    grid-column: 1 / 4;
  }
  .tp {
    display: flex;
    gap: 14px;
    font-size: 12px;
    color: var(--text-muted);
  }
  .btns {
    display: flex;
    gap: 6px;
    justify-content: flex-end;
  }
  code {
    font-family: var(--mono);
    font-size: 11.5px;
  }
  .adv {
    margin-top: 14px;
    border-top: 1px solid var(--border);
  }
  .adv summary {
    padding: 12px 0 4px;
    font-weight: 600;
    cursor: pointer;
    color: var(--text-muted);
  }
  .adv summary:hover {
    color: var(--text);
  }
  .acc {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
  }
</style>
