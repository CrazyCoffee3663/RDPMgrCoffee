// Автозаполнение веб-вкладок RDPMgrCoffee: внедряется в каждый документ главной рамки.
// Ищет поля логина/пароля и по фокусу просит хост показать список подходящих записей.
// Список рисует САМ МЕНЕДЖЕР своим окном поверх WebView: страница не может ни подделать
// клик по списку, ни запросить секрет напрямую — пароль приходит только после выбора
// записи пользователем в окне менеджера. Страница лишь заполняет поля полученными данными.
(function () {
  'use strict';
  try {
    if (window.top !== window || window.__rdpAf) return;
    if (!/^https?:$/.test(location.protocol)) return;
    if (!window.chrome || !window.chrome.webview) return;
    window.__rdpAf = true;

    var pendingPair = null;
    // После заполнения фокус может вернуться в поле (возврат фокуса при уничтожении
    // списка) — не открывать список заново сразу после выдачи
    var suppressUntil = 0;

    // Строкой: объектные сообщения ломают IPC-обработчик wry (TryGetWebMessageAsString)
    function send(o) { try { window.chrome.webview.postMessage(JSON.stringify(o)); } catch (e) {} }
    send({ t: 'af-hello', u: location.href });
    function typeOf(el) { return (el.type || 'text').toLowerCase(); }
    function isTextLike(el) {
      var t = typeOf(el);
      return t === 'text' || t === 'email' || t === 'tel' || t === 'url';
    }
    // 0 — не наше поле, 1 — логин, 2 — пароль
    function kindOf(el) {
      if (!el || el.tagName !== 'INPUT' || el.readOnly || el.disabled) return 0;
      if (typeOf(el) === 'password') return 2;
      if (!isTextLike(el)) return 0;
      var ac = (el.autocomplete || '').toLowerCase();
      if (ac.indexOf('username') >= 0 || ac === 'email' || ac === 'tel') return 1;
      var nm = ((el.name || '') + ' ' + (el.id || '')).toLowerCase();
      if (/user|login|email|mail|account|логин|почта/.test(nm)) return 1;
      var scope = el.form || document;
      if (scope.querySelector('input[type=password]')) return 1;
      return 0;
    }
    function pairFor(el) {
      var scope = el.form || document;
      var p = scope.querySelector('input[type=password]');
      var u = null;
      if (typeOf(el) === 'password') {
        var all = scope.querySelectorAll('input');
        for (var i = 0; i < all.length; i++) {
          if (all[i] === el) break;
          if (isTextLike(all[i]) && !all[i].readOnly && !all[i].disabled) u = all[i];
        }
      } else {
        u = el;
      }
      return { u: u, p: p };
    }
    function setVal(el, v) {
      var d = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value');
      if (d && d.set) d.set.call(el, v); else el.value = v;
      el.dispatchEvent(new Event('input', { bubbles: true }));
      el.dispatchEvent(new Event('change', { bubbles: true }));
    }
    function ask(el) {
      var r = el.getBoundingClientRect();
      pendingPair = pairFor(el);
      send({
        t: 'af-req',
        u: location.href,
        rect: { x: r.left, y: r.bottom, w: r.width },
        dpr: window.devicePixelRatio || 1
      });
    }
    function close() { send({ t: 'af-close' }); }

    document.addEventListener('focusin', function (e) {
      try {
        if (Date.now() < suppressUntil) return;
        if (kindOf(e.target)) ask(e.target); else close();
      } catch (err) {}
    }, true);
    document.addEventListener('mousedown', function (e) {
      try { if (!kindOf(e.target)) close(); } catch (err) {}
    }, true);
    document.addEventListener('keydown', function (e) {
      try { if (e.key === 'Escape') close(); } catch (err) {}
    }, true);
    window.addEventListener('scroll', function () { try { close(); } catch (err) {} }, true);
    window.addEventListener('resize', function () { try { close(); } catch (err) {} });

    window.chrome.webview.addEventListener('message', function (e) {
      try {
        var d = e.data;
        if (!d || typeof d !== 'object' || d.t !== 'af-fill' || !pendingPair) return;
        if (pendingPair.u && d.user) setVal(pendingPair.u, d.user);
        if (pendingPair.p && d.pass) setVal(pendingPair.p, d.pass);
        pendingPair = null;
        suppressUntil = Date.now() + 600;
      } catch (err) {}
    });
  } catch (e) {}
})();
