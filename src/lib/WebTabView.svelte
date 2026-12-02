<script lang="ts">
  // Веб-вкладка: страница живёт в ОТДЕЛЬНОМ окне WebView2 (дочерние webview на Windows
  // не отрисовываются). Эта вкладка — пульт: адрес, назад/вперёд, обновить, логин/пароль.
  import { onMount, onDestroy } from "svelte";
  import { api, errText, listen, parseConn } from "./api";
  import { app, type Tab } from "./state.svelte";
  import { copyPassword, copyUsername } from "./actions";
  import Icon from "./Icon.svelte";

  let { tab, active }: { tab: Tab; active: boolean } = $props();

  let label = "";
  let startedGen = -1;
  let url = $state("");
  let loading = $state(false);
  const item = $derived(tab.itemId ? app.item(tab.itemId) : undefined);
  const home = $derived(item ? (parseConn(item)?.uri ?? "") : (tab.quick?.address ?? ""));

  async function start() {
    const gen = tab.gen;
    startedGen = gen;
    if (label) api.webClose(label).catch(() => {});
    const myLabel = `web-${tab.key}-${gen}`;
    label = myLabel;
    url = home;
    tab.state = "connecting";
    try {
      await api.webOpen(myLabel, home, 0, 0, 1000, 700, app.settings.webUnsafe);
      // Переподключение/закрытие вкладки, пока webOpen был в пути: позднее окно закрываем
      if (tab.gen !== gen || !app.tab(tab.key)) {
        api.webClose(myLabel).catch(() => {});
        return;
      }
      tab.state = "connected";
    } catch (e) {
      if (tab.gen !== gen) return;
      tab.state = "error";
      tab.message = errText(e);
    }
  }

  onMount(() => {
    const un = listen<{ label: string; url: string; loading: boolean }>("web-nav", (e) => {
      if (e.payload.label !== label) return;
      url = e.payload.url;
      loading = e.payload.loading;
    });
    return () => {
      un.then((f) => f());
    };
  });
  onDestroy(() => {
    if (label) api.webClose(label).catch(() => {});
  });

  $effect(() => {
    if (tab.gen !== startedGen) start();
  });

  const nav = (op: "back" | "forward" | "reload" | "stop") => api.webNav(label, op).catch(() => {});
  const secure = $derived(/^https:/i.test(url));
</script>

<div class="wrap" class:hidden={!active}>
  <div class="bar">
    <button class="icon-btn" title="Назад" onclick={() => nav("back")}><Icon name="chevron" size={14} /></button>
    <button class="icon-btn fwd" title="Вперёд" onclick={() => nav("forward")}><Icon name="chevron" size={14} /></button>
    <button class="icon-btn" title={loading ? "Остановить" : "Обновить"} onclick={() => nav(loading ? "stop" : "reload")}>
      <Icon name={loading ? "x" : "refresh"} size={14} />
    </button>
    <button class="icon-btn" title="Домой: {home}" onclick={() => app.reconnect(tab.key)}><Icon name="home" size={14} /></button>
    <button class="icon-btn" title="Показать окно страницы" onclick={() => api.webFocus(label).catch(() => {})}>⧉</button>
    <div class="url" class:insecure={!secure} title={secure ? "Защищённое соединение (HTTPS)" : "Соединение без шифрования (HTTP)"}>
      <Icon name={secure ? "lock" : "alert"} size={12} />
      <span class="selectable">{url}</span>
    </div>
    {#if item}
      <button class="icon-btn" title="Копировать логин" onclick={() => copyUsername(item!)} disabled={!item.username}><Icon name="user" size={14} /></button>
      <button class="icon-btn" title="Копировать пароль" onclick={() => copyPassword(item!)} disabled={!item.hasPassword}><Icon name="key" size={14} /></button>
    {/if}
  </div>
  <div class="area">
    {#if tab.state === "error"}
      <div class="center">
        <Icon name="alert" size={26} />
        <div class="err selectable">{tab.message}</div>
        <button class="btn primary" onclick={() => app.reconnect(tab.key)}><Icon name="reconnect" size={14} /> Открыть снова</button>
      </div>
    {:else}
      <div class="center faint">
        <div>Страница открыта в отдельном окне.</div>
        <div class="rowbtns">
          <button class="btn primary" onclick={() => api.webFocus(label).catch(() => {})}>Показать окно</button>
          <button class="btn" onclick={() => api.openUrl(url || home)}>В системном браузере</button>
        </div>
      </div>
    {/if}
  </div>
</div>

<style>
  .wrap {
    position: absolute;
    inset: 0;
    display: flex;
    flex-direction: column;
    background: var(--bg);
  }
  .hidden {
    visibility: hidden;
  }
  .bar {
    display: flex;
    align-items: center;
    gap: 2px;
    padding: 4px 8px;
    border-bottom: 1px solid var(--border);
    background: var(--bg-panel);
  }
  .bar :global(.icon-btn:first-child svg) {
    transform: rotate(90deg);
  }
  .fwd :global(svg) {
    transform: rotate(-90deg);
  }
  .url {
    flex: 1;
    min-width: 0;
    display: flex;
    align-items: center;
    gap: 6px;
    margin: 0 6px;
    padding: 4px 10px;
    font-size: 12px;
    border-radius: 14px;
    background: var(--bg-sunken);
    color: var(--text-muted);
  }
  .url span {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .url.insecure {
    color: var(--warn);
  }
  .area {
    position: relative;
    flex: 1;
    min-height: 0;
    background: var(--bg);
  }
  .center {
    position: absolute;
    inset: 0;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    gap: 12px;
    padding: 20px;
    text-align: center;
    background: var(--bg);
    color: var(--text);
  }
  .rowbtns {
    display: flex;
    gap: 8px;
  }
  .err {
    color: var(--danger);
    max-width: 520px;
  }
</style>
