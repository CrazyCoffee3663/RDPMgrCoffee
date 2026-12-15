<script module lang="ts">
  /** Адреса, где Kerberos не сработал (до перезапуска программы) */
  const ntlmOnly = new Set<string>();
  /** Адреса, где подобрана ступень старого TLS (до перезапуска программы) */
  const tlsStage = new Map<string, string>();
</script>

<script lang="ts">
  import { onMount, onDestroy } from "svelte";
  import { api, errText, makeChannel } from "./api";
  import { app, type Tab } from "./state.svelte";
  import Icon from "./Icon.svelte";

  let { tab, active }: { tab: Tab; active: boolean } = $props();

  let el: HTMLDivElement;
  let ro: ResizeObserver;
  let startedGen = -1;
  let mounted = $state(false);
  let rectKey = $state("");

  function rect(): [number, number, number, number] {
    const r = el.getBoundingClientRect();
    const k = window.devicePixelRatio || 1;
    return [Math.round(r.left * k), Math.round(r.top * k), Math.round(r.width * k), Math.round(r.height * k)];
  }

  // Подключения, где Kerberos не сработал: до перезапуска программы сразу NTLM
  const key = () => tab.itemId ?? tab.quick?.address ?? "";
  let retried = false;
  let tlsTries = 0;
  // Одноразовый пароль из формы отказа аутентификации: живёт до переподключения вкладки
  let oncePw = "";
  let askPass = $state(false);
  let pwInput = $state("");

  async function start(forceNtlm = false, forceTls?: string) {
    const gen = tab.gen;
    startedGen = gen;
    try {
      const r = await api.open({ itemId: tab.itemId, quick: tab.quick?.address, quickProtocol: "rdp",
        quickUsername: tab.quick?.username, quickPassword: tab.quick?.password, cols: 0, rows: 0, rect: rect(), rdpLog: app.settings.rdpLog,
        forceNtlm: forceNtlm || ntlmOnly.has(key()), forceTls: forceTls ?? tlsStage.get(key()),
        password: oncePw || undefined },
        makeChannel<ArrayBuffer>());
      // Переподключение/закрытие вкладки, пока open был в пути: поздний сеанс закрываем,
      // иначе окно FreeRDP останется поверх интерфейса без управления
      if (tab.gen !== gen || !app.tab(tab.key)) {
        api.close(r.id).catch(() => {});
        return;
      }
      app.bindSession(tab.key, r.id);
      place();
    } catch (e) {
      if (tab.gen !== gen) return;
      tab.state = "error";
      tab.message = errText(e);
    }
  }

  const visible = $derived(
    active && !tab.detached && app.overlays === 0 && tab.state !== "closed" && tab.state !== "error",
  );

  function place() {
    if (tab.sessionId === null || !el) return;
    const [x, y, w, h] = rect();
    api.rdpPlace(tab.sessionId, x, y, w, h, visible && w > 0 && h > 0, active).catch(() => {});
  }

  onMount(() => {
    let raf = 0;
    ro = new ResizeObserver(() => {
      cancelAnimationFrame(raf);
      raf = requestAnimationFrame(() => (rectKey = rect().join(",")));
    });
    ro.observe(el);
    const onWin = () => (rectKey = rect().join(","));
    window.addEventListener("resize", onWin);
    mounted = true;
    return () => window.removeEventListener("resize", onWin);
  });

  onDestroy(() => ro?.disconnect());

  $effect(() => {
    if (mounted && tab.gen !== startedGen) {
      retried = false;
      tlsTries = 0;
      oncePw = "";
      askPass = false;
      start();
    }
  });

  // Отказ аутентификации (пустой/неверный пароль, 401 шлюза): спросить одноразовый
  // пароль и повторить — как mstsc, который в этом сценарии показывает окно ввода
  const ASK_PASS = "RDP_ASK_PASS\n";
  $effect(() => {
    if (tab.state === "error" && tab.message.startsWith(ASK_PASS)) {
      tab.message = tab.message.slice(ASK_PASS.length);
      pwInput = "";
      askPass = true;
    }
  });

  function submitPass() {
    if (!pwInput) return;
    oncePw = pwInput;
    pwInput = "";
    askPass = false;
    tab.sessionId = null;
    tab.state = "connecting";
    tab.message = "";
    start();
  }

  function focusEl(node: HTMLInputElement) {
    node.focus();
  }

  // Kerberos не договорился — один раз повторить через NTLM (как mstsc)
  const RETRY = "RDP_RETRY_NTLM\n";
  $effect(() => {
    if (tab.state === "error" && tab.message.startsWith(RETRY)) {
      const msg = tab.message.slice(RETRY.length);
      if (retried) {
        tab.message = msg;
        return;
      }
      retried = true;
      ntlmOnly.add(key());
      tab.sessionId = null;
      tab.state = "connecting";
      tab.message = "";
      app.toast("Kerberos не сработал — подключаюсь через NTLM");
      start(true);
    }
  });

  // Старый TLS сервера (за шлюзом не пробится): лестница отката 1.1 → 1.0 после сбоя handshake
  const TLS_RETRY = "RDP_RETRY_TLS:";
  $effect(() => {
    if (tab.state === "error" && tab.message.startsWith(TLS_RETRY)) {
      const nl = tab.message.indexOf("\n");
      const stage = tab.message.slice(TLS_RETRY.length, nl);
      const msg = tab.message.slice(nl + 1);
      if (tlsStage.get(key()) === stage || tlsTries >= 3) {
        tab.message = msg;
        return;
      }
      tlsTries += 1;
      tlsStage.set(key(), stage);
      tab.sessionId = null;
      tab.state = "connecting";
      tab.message = "";
      app.toast(stage === "modern" ? "Пробую современный TLS" : `Сервер со старым TLS — пробую TLS ${stage}`);
      start(false, stage);
    }
  });

  // Позиция и видимость нативного окна
  $effect(() => {
    void rectKey;
    void visible;
    void active;
    void tab.sessionId;
    place();
  });

  // Полноэкранный режим меняет раскладку скачком — подстрахуем размещение повторами,
  // иначе окно сеанса иногда остаётся в прежнем размере с чёрными полями
  $effect(() => {
    void app.fullscreen;
    if (!mounted) return;
    place();
    const t1 = setTimeout(place, 80);
    const t2 = setTimeout(place, 300);
    return () => {
      clearTimeout(t1);
      clearTimeout(t2);
    };
  });
</script>

<div class="wrap" class:hidden={!active} bind:this={el}>
  {#if tab.state === "connecting"}
    <div class="center muted">
      <div class="spinner"></div>
      Подключение к {tab.title}…
    </div>
  {:else if tab.state === "closed" || tab.state === "error"}
    <div class="center">
      <Icon name={tab.state === "error" ? "alert" : "plug"} size={28} />
      <div class="msg selectable" class:err={tab.state === "error"}>
        {tab.state === "error" ? tab.message || "Ошибка подключения" : "Сеанс RDP завершён"}
      </div>
      {#if askPass && tab.state === "error"}
        <form
          class="ask"
          onsubmit={(e) => {
            e.preventDefault();
            submitPass();
          }}
        >
          <input type="password" bind:value={pwInput} use:focusEl placeholder="Пароль" autocomplete="off" class="mono" />
          <div class="btns">
            <button class="btn primary" type="submit" disabled={!pwInput}>Подключиться</button>
            <button class="btn" type="button" onclick={() => (askPass = false)}>Отмена</button>
          </div>
          <small class="faint">Пароль используется только для этого подключения (и шлюза с теми же данными) и не сохраняется.</small>
        </form>
      {:else}
        <button class="btn primary" onclick={() => app.reconnect(tab.key)}>
          <Icon name="reconnect" size={14} /> Переподключиться
        </button>
      {/if}
    </div>
  {:else if tab.detached}
    <div class="center">
      <Icon name="copy" size={28} />
      <div class="msg">Сеанс открыт в отдельном окне</div>
      <button class="btn primary" onclick={() => tab.sessionId !== null && api.rdpAttach(tab.sessionId)}>
        Вернуть во вкладку
      </button>
      <small class="faint">Или просто закройте отдельное окно — сеанс вернётся сюда.</small>
    </div>
  {:else if app.overlays > 0 && active}
    <div class="center faint">Окно сеанса скрыто, пока открыт диалог</div>
  {/if}
</div>

<style>
  .wrap {
    position: absolute;
    inset: 0;
    background: #0d0f13;
    color: #c9cfdb;
  }
  .hidden {
    visibility: hidden;
  }
  .center {
    position: absolute;
    inset: 0;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    gap: 14px;
    text-align: center;
    padding: 20px;
  }
  .msg {
    max-width: 560px;
    white-space: pre-wrap;
    line-height: 1.5;
  }
  .err {
    color: #f58a8a;
  }
  .ask {
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 10px;
    width: 100%;
    max-width: 340px;
  }
  .ask input {
    width: 100%;
  }
  .btns {
    display: flex;
    gap: 10px;
  }
  .spinner {
    width: 26px;
    height: 26px;
    border: 3px solid #ffffff22;
    border-top-color: var(--accent);
    border-radius: 50%;
    animation: spin 0.8s linear infinite;
  }
  @keyframes spin {
    to {
      transform: rotate(360deg);
    }
  }
</style>
