// Chat page (console-webchat): sends messages without reloading, shows
// replies, statuses and progress as they arrive (server-sent events), and
// offers the session agent's @mention. Allowed by `script-src 'self'`;
// without this script the form still posts and the page reloads.
(function () {
  "use strict";
  var log = document.getElementById("cw-log");
  var form = document.getElementById("cw-composer");
  if (!log || !form) return;
  var text = document.getElementById("cw-text");
  var errorBox = document.getElementById("cw-error");
  var progress = document.getElementById("cw-progress");
  var menu = document.getElementById("cw-mentions");
  var mention = text ? text.getAttribute("data-mention") : null;

  function pad(n) { return n < 10 ? "0" + n : String(n); }
  function localTimes(root) {
    var times = root.querySelectorAll("time[datetime]");
    for (var i = 0; i < times.length; i++) {
      var d = new Date(times[i].getAttribute("datetime"));
      if (isNaN(d.getTime())) continue;
      times[i].textContent = pad(d.getHours()) + ":" + pad(d.getMinutes());
      times[i].title = d.toLocaleString();
    }
  }
  function nearBottom() {
    return log.scrollHeight - log.scrollTop - log.clientHeight < 80;
  }
  function toBottom() { log.scrollTop = log.scrollHeight; }

  localTimes(log);
  toBottom();

  function showError(msg) {
    if (!errorBox) return;
    errorBox.textContent = msg || "";
    errorBox.hidden = !msg;
  }

  function addEntry(html, seq) {
    if (document.getElementById("m" + seq)) return;
    var empty = log.querySelector("[data-empty]");
    if (empty) empty.parentNode.removeChild(empty);
    var stick = nearBottom();
    var tpl = document.createElement("template");
    tpl.innerHTML = html.trim();
    var node = tpl.content.firstElementChild;
    if (!node) return;
    localTimes(node);
    log.appendChild(node);
    log.setAttribute("data-after", String(seq));
    if (stick) toBottom();
  }

  function setStatus(data) {
    var li = document.getElementById("m" + data.seq);
    if (!li) return;
    var s = li.querySelector("[data-status]");
    if (!s) return;
    s.textContent = data.label;
    s.className = "cw-status cw-status--" + data.status;
    s.hidden = false;
  }

  function setProgress(t) {
    if (!progress) return;
    var span = progress.querySelector("[data-text]");
    if (span) span.textContent = t;
    progress.hidden = !t;
  }

  // ----- live updates ---------------------------------------------------
  var url = log.getAttribute("data-events");
  if (url && window.EventSource) {
    var after = log.getAttribute("data-after") || "0";
    var es = new EventSource(url + "?after=" + encodeURIComponent(after));
    es.addEventListener("entry", function (ev) {
      addEntry(ev.data, ev.lastEventId);
    });
    es.addEventListener("status", function (ev) {
      try { setStatus(JSON.parse(ev.data)); } catch (e) { /* ignore */ }
    });
    es.addEventListener("progress", function (ev) {
      setProgress(ev.data);
    });
  }

  // ----- sending --------------------------------------------------------
  var sending = false;
  function send() {
    if (sending || !text) return;
    if (!text.value.trim()) { text.focus(); return; }
    sending = true;
    showError("");
    var body = new URLSearchParams(new FormData(form));
    body.set("js", "1");
    fetch(form.action, {
      method: "POST",
      credentials: "same-origin",
      headers: { "Content-Type": "application/x-www-form-urlencoded" },
      body: body.toString()
    }).then(function (r) {
      if (r.status === 202) {
        text.value = "";
        closeMenu();
        return;
      }
      return r.json().then(function (j) {
        showError((j && j.error) || form.getAttribute("data-error"));
      }, function () {
        showError(form.getAttribute("data-error"));
      });
    }, function () {
      showError(form.getAttribute("data-error"));
    }).then(function () {
      sending = false;
      text.focus();
    });
  }

  form.addEventListener("submit", function (ev) {
    ev.preventDefault();
    send();
  });

  // ----- @mention menu ---------------------------------------------------
  // Typing "@" opens a menu of the agents that can be mentioned (in a
  // session, its agent); arrow keys move, Enter or Tab inserts, Escape
  // closes. The textarea is the menu's combobox.
  var options = menu ? Array.prototype.slice.call(menu.querySelectorAll("[role=option]")) : [];
  var active = -1;
  var dismissedAt = -1;

  // The "@..." being typed right before the caret, if any.
  function partial() {
    if (!mention || !text) return null;
    var upto = text.value.slice(0, text.selectionStart);
    var m = /(^|[^A-Za-z0-9_.+@-])@([A-Za-z0-9_-]*)$/.exec(upto);
    if (!m) return null;
    return { start: upto.length - m[2].length - 1, end: upto.length, typed: m[2].toLowerCase() };
  }
  function visible() {
    return options.filter(function (o) { return !o.hidden; });
  }
  function setActive(i) {
    var vis = visible();
    options.forEach(function (o) { o.setAttribute("aria-selected", "false"); });
    if (!vis.length) { active = -1; text.removeAttribute("aria-activedescendant"); return; }
    active = (i + vis.length) % vis.length;
    vis[active].setAttribute("aria-selected", "true");
    text.setAttribute("aria-activedescendant", vis[active].id);
  }
  function closeMenu() {
    if (!menu) return;
    menu.hidden = true;
    text.setAttribute("aria-expanded", "false");
    text.removeAttribute("aria-activedescendant");
    active = -1;
  }
  function updateMenu() {
    if (!menu) return;
    var p = partial();
    if (!p || p.start === dismissedAt) { closeMenu(); return; }
    var any = false;
    options.forEach(function (o) {
      var slug = o.getAttribute("data-slug");
      // Hidden once fully typed: nothing left to complete.
      o.hidden = !(slug.indexOf(p.typed) === 0 && slug !== p.typed);
      if (!o.hidden) any = true;
    });
    if (!any) { closeMenu(); return; }
    menu.hidden = false;
    text.setAttribute("aria-expanded", "true");
    setActive(active < 0 ? 0 : active);
  }
  function choose(option) {
    var p = partial();
    if (!p || !option) return;
    var ins = "@" + option.getAttribute("data-slug") + " ";
    var v = text.value;
    text.value = v.slice(0, p.start) + ins + v.slice(p.end);
    var pos = p.start + ins.length;
    text.setSelectionRange(pos, pos);
    text.focus();
    closeMenu();
  }
  options.forEach(function (o) {
    // mousedown keeps the focus (and the caret) in the textarea.
    o.addEventListener("mousedown", function (ev) {
      ev.preventDefault();
      choose(o);
    });
  });

  if (text) {
    text.addEventListener("input", function () {
      dismissedAt = -1;
      updateMenu();
    });
    text.addEventListener("click", updateMenu);
    text.addEventListener("blur", closeMenu);
    text.addEventListener("keydown", function (ev) {
      var open = menu && !menu.hidden;
      if (open && (ev.key === "ArrowDown" || ev.key === "ArrowUp")) {
        ev.preventDefault();
        setActive(active + (ev.key === "ArrowDown" ? 1 : -1));
      } else if (open && (ev.key === "Enter" || ev.key === "Tab") && !ev.ctrlKey && !ev.metaKey && !ev.shiftKey && !ev.isComposing) {
        ev.preventDefault();
        choose(visible()[active]);
      } else if (open && ev.key === "Escape") {
        ev.preventDefault();
        var p = partial();
        dismissedAt = p ? p.start : -1;
        closeMenu();
      } else if (ev.key === "Enter" && (ev.ctrlKey || ev.metaKey)) {
        ev.preventDefault();
        send();
      }
    });
    text.addEventListener("keyup", function (ev) {
      if (ev.key === "ArrowLeft" || ev.key === "ArrowRight" || ev.key === "Home" || ev.key === "End") updateMenu();
    });
  }
})();
