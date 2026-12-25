// Usage page run id copy buttons (run-cost-trace): copies the full run id of
// a row to the clipboard. Allowed by `script-src 'self'`; no inline script.
(function () {
  "use strict";
  function flash(btn) {
    var old = btn.textContent;
    btn.textContent = btn.getAttribute("data-copied") || old;
    setTimeout(function () { btn.textContent = old; }, 1500);
  }
  function fallback(text) {
    var t = document.createElement("textarea");
    t.value = text;
    t.setAttribute("readonly", "");
    t.style.position = "fixed";
    t.style.opacity = "0";
    document.body.appendChild(t);
    t.select();
    try { document.execCommand("copy"); } catch (e) { /* ignore */ }
    document.body.removeChild(t);
  }
  document.addEventListener("click", function (ev) {
    var btn = ev.target.closest ? ev.target.closest("[data-copy]") : null;
    if (!btn) return;
    var text = btn.getAttribute("data-copy");
    if (navigator.clipboard && navigator.clipboard.writeText) {
      navigator.clipboard.writeText(text).then(
        function () { flash(btn); },
        function () { fallback(text); flash(btn); }
      );
    } else {
      fallback(text);
      flash(btn);
    }
  });
})();
