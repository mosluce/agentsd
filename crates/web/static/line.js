// LINE page live update (line-shared-oa): while a group claim code is shown,
// poll `<ws>/line/groups.json` and open the LINE page again (a GET, never a
// re-POST) when the number of claimed groups changes, so the new group
// appears without a manual reload. Only loaded with a claim code on the page;
// allowed by `script-src 'self'`.
(function () {
  "use strict";
  var el = document.querySelector("[data-line-poll]");
  if (!el) return;
  var url = el.getAttribute("data-line-poll");
  var count = el.getAttribute("data-count");
  var href = el.getAttribute("data-href");
  var INTERVAL_MS = 4000;
  var MAX_MS = 11 * 60 * 1000; // the code is valid for 10 minutes
  var started = Date.now();
  var timer = null;

  function stop() {
    if (timer) clearTimeout(timer);
    timer = null;
  }

  function schedule() {
    stop();
    if (Date.now() - started > MAX_MS) return;
    timer = setTimeout(check, INTERVAL_MS);
  }

  function check() {
    if (document.hidden) return; // resumed by visibilitychange
    fetch(url, { credentials: "same-origin", headers: { Accept: "application/json" } })
      .then(function (r) { return r.ok ? r.json() : null; })
      .then(function (p) {
        if (p && String(p.count) !== count) {
          window.location.assign(href);
          return;
        }
        schedule();
      })
      .catch(schedule);
  }

  document.addEventListener("visibilitychange", function () {
    if (document.hidden) stop();
    else check();
  });
  schedule();
})();
