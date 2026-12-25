// Setup guide live progress (shared-discord-bot): while the guide is
// unfinished, poll `<ws>/setup/progress` and reload the page when the number
// of completed steps changes (for example after `/agent bind` in Discord).
// Only loaded on an unfinished setup page; allowed by `script-src 'self'`.
(function () {
  "use strict";
  var el = document.querySelector("[data-setup-progress]");
  if (!el) return;
  var url = el.getAttribute("data-setup-progress");
  var done = el.getAttribute("data-done");
  var INTERVAL_MS = 5000;
  var MAX_MS = 30 * 60 * 1000; // stop after 30 minutes on the page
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
        if (p && String(p.done) !== done) {
          window.location.reload();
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
