// Console search dialog (console-search change). Progressive enhancement
// only: every page works without this script, and the dialog's form falls
// back to the server-rendered search page. Text is written with
// textContent only; the copy comes from the dialog's data-* attributes.
(function () {
  "use strict";

  var dialog = document.getElementById("cs-dialog");
  if (!dialog || typeof dialog.showModal !== "function") {
    return;
  }
  var input = document.getElementById("cs-dialog-q");
  var list = document.getElementById("cs-dialog-list");
  var status = dialog.querySelector(".cs-dialog-status");
  var endpoint = dialog.getAttribute("data-endpoint");
  var hits = [];
  var active = -1;
  var timer = null;
  var seq = 0;
  var opener = null;

  // The shortcut hint is hidden until this script can honour it.
  var isMac = /Mac|iPhone|iPad/.test(navigator.platform || "");
  var kbds = document.querySelectorAll(".side-search-kbd");
  for (var k = 0; k < kbds.length; k++) {
    if (isMac && kbds[k].getAttribute("data-mac")) {
      kbds[k].textContent = kbds[k].getAttribute("data-mac");
    }
    kbds[k].hidden = false;
  }

  function clear() {
    while (list.firstChild) {
      list.removeChild(list.firstChild);
    }
  }

  function setActive(i) {
    var items = list.children;
    for (var j = 0; j < items.length; j++) {
      items[j].setAttribute("aria-selected", j === i ? "true" : "false");
    }
    active = i;
    if (i >= 0 && items[i]) {
      input.setAttribute("aria-activedescendant", items[i].id);
      if (items[i].scrollIntoView) {
        items[i].scrollIntoView({ block: "nearest" });
      }
    } else {
      input.removeAttribute("aria-activedescendant");
    }
  }

  function render(found) {
    hits = found;
    clear();
    for (var i = 0; i < found.length; i++) {
      var li = document.createElement("li");
      li.id = "cs-dialog-opt-" + i;
      li.setAttribute("role", "option");
      li.setAttribute("aria-selected", "false");
      var a = document.createElement("a");
      a.href = found[i].href;
      a.tabIndex = -1;
      var strong = document.createElement("strong");
      strong.textContent = found[i].label;
      var span = document.createElement("span");
      span.textContent = found[i].location;
      a.appendChild(strong);
      a.appendChild(span);
      li.appendChild(a);
      list.appendChild(li);
    }
    input.setAttribute("aria-expanded", found.length > 0 ? "true" : "false");
    setActive(found.length > 0 ? 0 : -1);
    status.textContent =
      found.length === 0 && input.value.trim() !== ""
        ? dialog.getAttribute("data-empty")
        : "";
  }

  function query() {
    var q = input.value;
    var mine = ++seq;
    if (q.trim() === "") {
      render([]);
      return;
    }
    fetch(endpoint + "?q=" + encodeURIComponent(q), {
      credentials: "same-origin",
      headers: { Accept: "application/json" },
    })
      .then(function (resp) {
        if (!resp.ok) {
          throw new Error("search failed: " + resp.status);
        }
        return resp.json();
      })
      .then(function (data) {
        if (mine === seq) {
          render(Array.isArray(data.hits) ? data.hits : []);
        }
      })
      .catch(function () {
        if (mine === seq) {
          render([]);
          status.textContent = dialog.getAttribute("data-error");
        }
      });
  }

  function open() {
    if (dialog.open) {
      input.focus();
      input.select();
      return;
    }
    opener = document.activeElement;
    input.value = "";
    render([]);
    dialog.showModal();
    input.focus();
  }

  dialog.addEventListener("close", function () {
    if (timer) {
      clearTimeout(timer);
      timer = null;
    }
    seq++;
    if (opener && typeof opener.focus === "function" && document.contains(opener)) {
      opener.focus();
    }
    opener = null;
  });

  // A click on the backdrop (the dialog element itself) closes it.
  dialog.addEventListener("click", function (e) {
    if (e.target === dialog) {
      dialog.close();
    }
  });

  var closer = dialog.querySelector("[data-close]");
  if (closer) {
    closer.addEventListener("click", function () {
      dialog.close();
    });
  }

  input.addEventListener("input", function () {
    if (timer) {
      clearTimeout(timer);
    }
    // Until the new results arrive, Enter opens the search page instead of
    // a result of the previous query.
    setActive(-1);
    timer = setTimeout(query, 120);
  });

  input.addEventListener("keydown", function (e) {
    if (e.key === "ArrowDown") {
      e.preventDefault();
      if (hits.length > 0) {
        setActive((active + 1) % hits.length);
      }
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      if (hits.length > 0) {
        setActive(active <= 0 ? hits.length - 1 : active - 1);
      }
    } else if (e.key === "Escape") {
      // A search input would first only clear its text; Esc closes at once.
      e.preventDefault();
      dialog.close();
    } else if (e.key === "Enter") {
      if (active >= 0 && hits[active]) {
        e.preventDefault();
        window.location.assign(hits[active].href);
      }
      // Otherwise the form submits to the search page.
    }
  });

  document.addEventListener("keydown", function (e) {
    if ((e.metaKey || e.ctrlKey) && !e.altKey && !e.shiftKey && (e.key === "k" || e.key === "K")) {
      e.preventDefault();
      open();
    }
  });
})();
