"""Generate the static console mockup (mockup/*.html) from the .ftl copy deck.

The mockup renders every string from locales/<lang>/console.ftl, so copy edits
show up in the mockup after re-running this script. console.css is hand-written
and is not touched.

usage: python3 docs/console-ux/gen_mockup.py
"""
import html
import re
import sys
from pathlib import Path

ROOT = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(__file__).resolve().parent
OUT = ROOT / "mockup"

# ----------------------------------------------------------------- fluent-lite


def parse_ftl(p):
    msgs, cur = {}, None
    for line in p.read_text(encoding="utf-8").splitlines():
        m = re.match(r"^(-?[a-zA-Z][a-zA-Z0-9_-]*) =\s?(.*)$", line)
        if m:
            cur = m.group(1)
            msgs[cur] = [m.group(2)]
        elif line.startswith((" ", "\t")) and cur:
            msgs[cur].append(line)
        else:
            cur = None if line.startswith("#") or not line.strip() else cur
    return {k: "\n".join(v) for k, v in msgs.items()}


LANGS = ["en", "zh-Hant", "ja"]
FTL = {l: parse_ftl(ROOT / "locales" / l / "console.ftl") for l in LANGS}


def t(lang, msg_id, **v):
    src = FTL[lang][msg_id]
    sel = re.match(r"^\{ \$(\w+) ->\n(.*)\n\s*\}$", src, re.S)
    if sel:
        var = sel.group(1)
        variants, default = {}, None
        for line in sel.group(2).splitlines():
            vm = re.match(r"^\s*(\*?)\[(\w+)\]\s?(.*)$", line)
            if vm:
                variants[vm.group(2)] = vm.group(3)
                if vm.group(1):
                    default = vm.group(3)
        n = v.get(var)
        src = variants.get("one") if str(n) == "1" and "one" in variants else default
    out = html.escape(src, quote=False)
    out = out.replace("{ -product-name }", html.escape(FTL[lang]["-product-name"]))
    for k, val in v.items():
        out = out.replace("{ $" + k + " }", str(val))
    missing = re.findall(r"\{ \$\w+ \}", out)
    assert not missing, (msg_id, missing)
    return out


# ------------------------------------------------------------------ sample data

WS = "Acme Studio"
WS_ID = "3f9c2a1e-7b4d-4c8e-9a21-5d6e7f8a9b0c"
USER = "Mei Chen"
USER_ID = "284019573920184321"
BOT = "Acme Helper"
BOT_HANDLE = "@acme-helper"
BOT_ID = "1301928374650192837"
APP_ID = "1301928374650192837"
PERMS = "309237746752"
INVITE = f"https://discord.com/oauth2/authorize?client_id={APP_ID}&amp;scope=bot+applications.commands&amp;permissions={PERMS}"

LANG_NAMES = [("en", "English"), ("zh-Hant", "繁體中文"), ("ja", "日本語")]

NAV = [
    ("overview", "nav-overview", "overview.html"),
    ("setup", "nav-setup", "setup.html"),
    ("agents", "nav-agents", "agents.html"),
    ("bot", "nav-bot", "bot.html"),
    ("servers", "nav-servers", "servers.html"),
    ("usage", "nav-usage", "usage.html"),
    ("members", "nav-members", "members.html"),
    ("settings", "nav-settings", "settings.html"),
]

TONE_DOT = {"success": "tone-success", "warning": "tone-warning", "danger": "tone-danger",
            "info": "tone-info", "neutral": "tone-neutral"}


def lang_menu(lang, page):
    cur_attr = ' aria-current="true"'
    items = "".join(
        f'<li><button type="submit" name="lang" value="{code}" lang="{code}"'
        f'{cur_attr if code == lang else ""}>{name}</button></li>'
        for code, name in LANG_NAMES
    )
    cur = dict(LANG_NAMES)[lang]
    return f"""
  <details class="menu">
    <summary aria-label="{t(lang, 'common-lang-label')}: {cur}"><span class="label">{cur}</span></summary>
    <div class="menu-panel">
      <form method="post" action="/console/lang">
        <input type="hidden" name="csrf" value="mock">
        <input type="hidden" name="next" value="/console/w/{WS_ID}/{page}">
        <ul>{items}</ul>
      </form>
    </div>
  </details>"""


def header(lang, page, workspace=True):
    ws = ""
    if workspace:
        ws = f"""
  <details class="menu menu--left">
    <summary aria-label="{t(lang, 'nav-current-workspace', name=WS)}"><span class="label">{WS}</span></summary>
    <div class="menu-panel">
      <div class="menu-meta">{t(lang, 'nav-workspace-switcher')}</div>
      <ul>
        <li><a href="overview.html" aria-current="true">{WS}</a></li>
        <li><a href="workspaces.html">Kenji's Lab</a></li>
      </ul>
      <hr>
      <ul><li><a href="workspace-new.html">+ {t(lang, 'nav-workspace-new')}</a></li></ul>
    </div>
  </details>"""
    account = f"""
  <details class="menu menu--account">
    <summary aria-label="{t(lang, 'common-user-menu')}"><span class="avatar avatar--sm" aria-hidden="true">MC</span><span class="label">{USER}</span></summary>
    <div class="menu-panel">
      <div class="menu-meta">{t(lang, 'common-signed-in-as', name=USER)}<br>{t(lang, 'common-user-id', id=USER_ID)}</div>
      <hr>
      <form method="post" action="/console/logout"><input type="hidden" name="csrf" value="mock">
        <button type="submit" formaction="login.html" formmethod="get">{t(lang, 'common-sign-out')}</button></form>
    </div>
  </details>""" if workspace else ""
    return f"""<a class="skip-link" href="#main">{t(lang, 'common-skip-link')}</a>
<header class="app-header">
  <a class="brand" href="index.html"><span class="brand-mark" aria-hidden="true">A</span>{FTL[lang]['-product-name']}</a>{ws}
  <span class="header-spacer"></span>{lang_menu(lang, page)}{account}
</header>"""


def sidebar(lang, active, setup=None, bot_tone="success", bot_label=None, usage_alert=False):
    bot_label = bot_label or t(lang, "bot-status-connected")
    items = []
    for key, label_key, href in NAV:
        if key == "setup" and not setup:
            continue
        extra = ""
        if key == "setup":
            extra = f'<span class="nav-extra badge badge--info badge--plain">{setup}</span>'
        if key == "bot":
            extra = f'<span class="nav-extra {TONE_DOT[bot_tone]}"><span class="dot" aria-hidden="true"></span><span class="visually-hidden">{bot_label}</span></span>'
        if key == "usage" and usage_alert:
            extra = '<span class="nav-extra tone-danger" aria-hidden="true">!</span>'
        cur = ' aria-current="page"' if key == active else ""
        items.append(f'<li><a href="{href}"{cur}>{t(lang, label_key)}{extra}</a></li>')
    return f"""<nav class="sidebar" aria-label="{t(lang, 'nav-label')}">
  <ul class="nav">
    {''.join(items)}
  </ul>
</nav>"""


def footer(lang):
    return f"""<footer class="footer">
  <a href="#">{t(lang, 'common-footer-docs')}</a>
  <span>{t(lang, 'common-footer-version', version='0.4.0')}</span>
</footer>"""


def page(filename, title, body, *, lang="en", active=None, setup=None, bot_tone="success",
         bot_label=None, usage_alert=False, shell=True, page_path="", note=None):
    note_html = f'<p class="mock-note">Mockup: {note}</p>' if note else ""
    if shell:
        content = f"""{header(lang, page_path)}
<div class="shell">
{sidebar(lang, active, setup, bot_tone, bot_label, usage_alert)}
<main id="main" class="main" tabindex="-1"><div class="main-inner">
{note_html}{body}
</div></main>
</div>
{footer(lang)}"""
    else:
        content = f"""{header(lang, page_path, workspace=False)}
<main id="main" class="center-page" tabindex="-1">
{note_html}{body}
</main>
{footer(lang)}"""
    doc = f"""<!doctype html>
<html lang="{lang}">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="light dark">
<title>{title} · {FTL[lang]['-product-name']}</title>
<link rel="stylesheet" href="console.css">
</head>
<body>
{content}
</body>
</html>
"""
    (OUT / filename).write_text(doc, encoding="utf-8")


def alert(tone, title, body, action=None, role=None):
    icon = {"success": "✓", "warning": "!", "danger": "!", "info": "i"}[tone]
    r = f' role="{role}"' if role else ""
    act = f'<p><a class="btn btn--small" href="{action[1]}">{action[0]}</a></p>' if action else ""
    ttl = f'<p class="alert-title">{title}</p>' if title else ""
    return f"""<div class="alert alert--{tone}"{r}><span class="alert-icon" aria-hidden="true">{icon}</span>
<div class="alert-body">{ttl}<p>{body}</p>{act}</div></div>"""


def flash(tone, body):
    return alert(tone, None, body, role="status")


def head(title, intro=None, action=None):
    i = f"<p>{intro}</p>" if intro else ""
    a = f'<a class="btn btn--primary" href="{action[1]}">{action[0]}</a>' if action else ""
    return f'<div class="page-head"><div><h1>{title}</h1>{i}</div>{a}</div>'


def badge(tone, text):
    return f'<span class="badge badge--{tone}">{text}</span>'


def form_open(action, extra=""):
    return f'<form method="post" action="{action}" novalidate{extra}><input type="hidden" name="csrf" value="mock">'


# ------------------------------------------------------------------ components


def checklist(lang, states, current, expanded=True):
    """states: list of (key, action_key, href, state) state in done|todo|problem."""
    lis = []
    n = 0
    for key, action_key, href, state in states:
        n += 1
        cls = {"done": "step--done", "todo": "", "problem": "step--problem"}[state]
        if n == current:
            cls += " step--current"
        icon = {"done": "✓", "todo": str(n), "problem": "!"}[state]
        status = {"done": "setup-status-done", "todo": "setup-status-todo", "problem": "setup-status-problem"}[state]
        detail = ""
        if n == current and expanded:
            detail = f'<div class="step-detail"><a class="btn btn--primary btn--small" href="{href}">{t(lang, action_key)}</a></div>'
        lis.append(f"""<li class="{cls.strip()}"><span class="step-icon" aria-hidden="true">{icon}</span>
<div class="step-body"><span class="step-title">{t(lang, key)}</span> <span class="step-status">· {t(lang, status)}</span>{detail}</div></li>""")
    return f'<ol class="checklist">{"".join(lis)}</ol>'


def steps_state(done_upto, problem=None):
    base = [
        ("setup-step-token", "setup-step-token-action", "bot-empty.html"),
        ("setup-step-intent", "setup-step-intent-action", "bot-intent.html"),
        ("setup-step-invite", "setup-step-invite-action", "setup.html#invite"),
        ("setup-step-allow", "setup-step-allow-action", "servers.html"),
        ("setup-step-agent", "setup-step-agent-action", "agent-new.html"),
        ("setup-step-bind", "setup-step-bind-action", "setup.html#bind"),
    ]
    out = []
    for i, (k, a, h) in enumerate(base, 1):
        st = "done" if i <= done_upto else "todo"
        if problem == i:
            st = "problem"
        out.append((k, a, h, st))
    return out


def quota_block(lang, amount, quota, remaining, percent, reset, tone=None, compact=False):
    tone_cls = f" meter--{tone}" if tone else ""
    width = min(percent, 100)
    label = t(lang, "usage-quota-percent", percent=percent)
    rem = t(lang, "usage-quota-remaining", remaining=remaining) if percent < 100 else t(lang, "usage-quota-over", amount="$0.42")
    big = f'<p class="big-number">{t(lang, "usage-quota-used", amount=amount, quota=quota)}</p>'
    return f"""{big}
<div class="meter{tone_cls}" role="img" aria-label="{label}"><span style="width:{width}%"></span></div>
<div class="meter-legend"><span>{label}</span><span>{rem}</span><span>{t(lang, 'usage-quota-resets', resetDate=reset)}</span></div>"""


# ======================================================================= pages


def build_login():
    lang = "en"
    body = f"""
<div class="card stack">
  <h1>{t(lang, 'auth-title')}</h1>
  {alert('info', None, t(lang, 'auth-reason-expired'), role='status')}
  <p>{t(lang, 'auth-intro')}</p>
  {form_open('/console/auth/discord')}
    <button class="btn btn--primary" type="submit" formaction="workspaces.html" formmethod="get" style="width:100%">{t(lang, 'auth-submit')}</button>
  </form>
  <p class="muted small">{t(lang, 'auth-scope-note')}</p>
</div>"""
    page("login.html", t(lang, "auth-title"), body, shell=False, page_path="",
         note="shown with ?reason=expired. Other reasons swap the info message.")


def build_workspaces():
    lang = "en"
    rows = [
        (WS, badge("info", t(lang, "workspaces-role-owner")), badge("success", t(lang, "bot-status-connected")), "overview.html"),
        ("Kenji's Lab", badge("neutral", t(lang, "workspaces-role-admin")), badge("danger", t(lang, "bot-status-invalid")), "overview-ready.html"),
        ("Old Sandbox Workspace With A Rather Long Name For Testing", badge("neutral", t(lang, "workspaces-role-admin")), badge("warning", t(lang, "workspaces-suspended")), "suspended.html"),
    ]
    lis = "".join(
        f'<li class="card" style="padding:var(--space-4)"><a href="{h}" style="font-weight:600">{n}</a>'
        f'<div class="btn-row" style="margin-top:var(--space-2)">{r}{b}</div></li>'
        for n, r, b, h in rows
    )
    body = f"""
<h1>{t(lang, 'workspaces-title')}</h1>
<p class="muted">{t(lang, 'workspaces-intro')}</p>
<ul style="list-style:none;padding:0;display:grid;gap:var(--space-3)">{lis}</ul>
<p><a href="workspace-new.html">{t(lang, 'workspaces-new-link')}</a></p>"""
    page("workspaces.html", t(lang, "workspaces-title"), body, shell=False)


def build_workspace_new():
    lang = "en"
    body = f"""
<h1>{t(lang, 'workspaces-new-title')}</h1>
<p>{t(lang, 'workspaces-new-intro')}</p>
<div class="error-summary" role="alert" tabindex="-1">
  <h2>{t(lang, 'common-error-summary', count=1)}</h2>
  <ul><li><a href="#code">{t(lang, 'workspaces-error-code-invalid')}</a></li></ul>
</div>
{form_open('/console/workspaces')}
  <div class="field field--error">
    <label for="code">{t(lang, 'workspaces-field-code')}</label>
    <p class="hint" id="code-hint">{t(lang, 'workspaces-field-code-hint')}</p>
    <p class="field-error" id="code-error">{t(lang, 'workspaces-error-code-invalid')}</p>
    <input class="input input--mono" id="code" name="code" autocomplete="off" spellcheck="false" aria-invalid="true" aria-describedby="code-hint code-error" value="K7QF-2M9X-ABCD-EFGH">
  </div>
  <div class="field">
    <label for="name">{t(lang, 'workspaces-field-name')}</label>
    <p class="hint" id="name-hint">{t(lang, 'workspaces-field-name-hint', max=60)}</p>
    <input class="input" id="name" name="name" maxlength="60" aria-describedby="name-hint" value="{WS}">
  </div>
  <div class="btn-row"><button class="btn btn--primary" type="submit" formaction="setup.html" formmethod="get">{t(lang, 'workspaces-new-submit')}</button></div>
</form>
<p class="muted small" style="margin-top:var(--space-5)">{t(lang, 'workspaces-new-no-code')}</p>"""
    page("workspace-new.html", t(lang, "workspaces-new-title"), body, shell=False,
         note="invite code rejected (used / expired / unknown all share one message).")


def overview_body(lang, *, setup_done=3, alerts="", ready=False, quota=None):
    parts = [head(t(lang, "overview-title"))]
    if alerts:
        parts.append(f'<div class="alerts">{alerts}</div>')
    if not ready:
        parts.append(f"""
<section class="card" aria-labelledby="setup-h" style="margin-bottom:var(--space-5)">
  <div class="card-title"><h2 id="setup-h">{t(lang, 'setup-card-title')}</h2><span class="muted">{t(lang, 'setup-progress', done=setup_done, total=6)}</span></div>
  <progress class="progress" max="6" value="{setup_done}">{setup_done}/6</progress>
  {checklist(lang, steps_state(setup_done), setup_done + 1)}
  <p class="small"><a href="setup.html">{t(lang, 'setup-view-guide')}</a></p>
</section>""")
    if ready:
        agents_html = f"""<p>{t(lang, 'overview-agents-summary', active=3, disabled=1)}</p>
  <p class="small muted">{t(lang, 'overview-agents-recent')}</p>
  <ul class="small"><li><a href="agent-edit.html">Writing Helper</a></li><li><a href="agent-edit.html">Ops Assistant</a></li><li><a href="agent-edit.html">Translator</a> {badge('danger', t(lang, 'agents-status-model-unavailable'))}</li></ul>"""
        q = quota or ("$41.10", "$50.00", "$8.90", 82, "warning")
        usage_html = quota_block(lang, q[0], q[1], q[2], q[3], "2026-12-01", tone=q[4])
        servers = 2
    else:
        agents_html = f"<p class=\"muted\">{t(lang, 'overview-agents-none')}</p>"
        usage_html = quota_block(lang, "$0.00", "$50.00", "$50.00", 0, "2026-12-01")
        servers = 0
    parts.append(f"""
<div class="grid">
  <section class="card" aria-labelledby="bot-h">
    <div class="card-title"><h2 id="bot-h">{t(lang, 'overview-bot-card')}</h2>{badge('success', t(lang, 'bot-status-connected'))}</div>
    <div class="identity"><span class="avatar" aria-hidden="true">AH</span><div><strong>{BOT}</strong><br><span class="muted small">{BOT_HANDLE}</span></div></div>
    <p class="small" style="margin-top:var(--space-3)">{t(lang, 'overview-bot-servers', count=servers)}</p>
    <p><a href="bot.html">{t(lang, 'overview-bot-manage')}</a></p>
  </section>
  <section class="card" aria-labelledby="agents-h">
    <div class="card-title"><h2 id="agents-h">{t(lang, 'overview-agents-card')}</h2></div>
    {agents_html}
    <p><a href="agents.html">{t(lang, 'overview-agents-manage')}</a></p>
  </section>
  <section class="card" aria-labelledby="usage-h">
    <div class="card-title"><h2 id="usage-h">{t(lang, 'overview-usage-card')}</h2></div>
    {usage_html}
    <p style="margin-top:var(--space-3)"><a href="usage.html">{t(lang, 'overview-usage-view')}</a></p>
  </section>
</div>""")
    return "\n".join(parts)


def build_overviews():
    for lang, fn in [("en", "overview.html"), ("zh-Hant", "overview.zh-Hant.html"), ("ja", "overview.ja.html")]:
        flash_html = flash("success", t(lang, "bot-flash-registered", name=BOT))
        page(fn, t(lang, "overview-title"), overview_body(lang, alerts=flash_html), lang=lang,
             active="overview", setup=t(lang, "nav-setup-progress", done=3, total=6), page_path="",
             note=None if lang == "en" else "same state as overview.html, for string-length checks.")
    lang = "en"
    alerts = (
        alert("warning", t(lang, "alert-quota-warning-title", percent=82),
              t(lang, "alert-quota-warning", remaining="$8.90", quota="$50.00", resetDate="2026-12-01"),
              (t(lang, "overview-usage-view"), "usage.html"))
        + alert("danger", t(lang, "alert-model-unavailable-title", count=1),
                t(lang, "alert-model-unavailable", count=1),
                (t(lang, "alert-model-unavailable-action"), "agent-edit.html"))
    )
    page("overview-ready.html", t(lang, "overview-title"),
         flash("success", f"<strong>{t(lang, 'setup-complete-title')}.</strong> {t(lang, 'setup-complete-body')}")
         .replace('<div class="alert alert--success" role="status">', '<div class="alert alert--success" role="status" style="margin-bottom:var(--space-4)">')
         + overview_body(lang, ready=True, alerts=alerts),
         active="overview", note="setup complete (one-time banner), quota at 82%, one agent's model removed.")
    alerts = alert("danger", t(lang, "alert-quota-exhausted-title"),
                   t(lang, "alert-quota-exhausted", quota="$50.00", resetDate="2026-12-01"),
                   (t(lang, "overview-usage-view"), "usage.html"))
    page("quota-exhausted.html", t(lang, "overview-title"),
         overview_body(lang, ready=True, alerts=alerts, quota=("$50.42", "$50.00", "$0.00", 101, "danger")),
         active="overview", usage_alert=True, note="monthly limit used up. The bar is full; text shows the real percentage.")


def build_setup():
    lang = "en"
    perms = "".join(f"<li>{t(lang, 'setup-invite-perm-' + p)}</li>" for p in
                    ["view", "send", "history", "threads", "thread-send", "files", "commands"])

    def sh(n, key, state):
        icon = {"done": "✓", "todo": str(n), "problem": "!"}[state]
        cls = {"done": "step--done", "todo": "", "problem": "step--problem"}[state]
        status = {"done": "setup-status-done", "todo": "setup-status-todo", "problem": "setup-status-problem"}[state]
        return f'<h2 class="{cls}"><span class="step-icon" aria-hidden="true">{icon}</span>{t(lang, key)} <span class="badge badge--{"success" if state == "done" else "neutral"}">{t(lang, status)}</span></h2>'

    body = f"""
{head(t(lang, 'setup-title'), t(lang, 'setup-intro'))}
<section class="card" style="margin-bottom:var(--space-5)">
  <div class="card-title"><h2>{t(lang, 'setup-card-title')}</h2><span class="muted">{t(lang, 'setup-progress', done=3, total=6)}</span></div>
  <progress class="progress" max="6" value="3">3/6</progress>
  {checklist(lang, steps_state(3), 4, expanded=False)}
</section>
<div class="stack-lg">
<section class="card guide-step" id="create">
  {sh(1, 'setup-create-title', 'done')}
  <ol><li>{t(lang, 'setup-create-1')} <a href="https://discord.com/developers/applications" target="_blank" rel="noopener">{t(lang, 'setup-portal-link')}<span class="visually-hidden"> {t(lang, 'common-opens-new-tab')}</span></a></li>
  <li>{t(lang, 'setup-create-2')}</li><li>{t(lang, 'setup-create-3')}</li><li>{t(lang, 'setup-create-4')}</li></ol>
</section>
<section class="card guide-step" id="intent">
  {sh(2, 'setup-intent-title', 'done')}
  <ol><li>{t(lang, 'setup-intent-1')}</li><li>{t(lang, 'setup-intent-2')}</li></ol>
  <p class="muted">{t(lang, 'setup-intent-why')}</p>
  <p>{t(lang, 'bot-intent-label')}: {badge('success', t(lang, 'bot-intent-on'))}</p>
</section>
<section class="card guide-step" id="token">
  {sh(3, 'setup-token-title', 'done')}
  <ol><li>{t(lang, 'setup-token-1')}</li><li>{t(lang, 'setup-token-2')}</li></ol>
  <p>{badge('success', t(lang, 'bot-status-connected'))} <strong>{BOT}</strong> <span class="muted">{BOT_HANDLE}</span> · <a href="bot.html">{t(lang, 'nav-bot')}</a></p>
</section>
<section class="card guide-step" id="invite">
  {sh(4, 'setup-invite-title', 'done')}
  <p>{t(lang, 'setup-invite-intro')}</p>
  <div class="field">
    <label for="invite-url">{t(lang, 'setup-invite-url-label')}</label>
    <p class="hint" id="invite-hint">{t(lang, 'common-copy-hint')}</p>
    <div class="copy-field"><input class="input" id="invite-url" readonly aria-describedby="invite-hint" value="{INVITE}">
    <a class="btn" href="{INVITE}" target="_blank" rel="noopener">{t(lang, 'setup-invite-open')}<span class="visually-hidden"> {t(lang, 'common-opens-new-tab')}</span></a></div>
  </div>
  <p>{t(lang, 'setup-invite-perms')}</p><ul class="small">{perms}</ul>
  <p class="muted small">{t(lang, 'setup-invite-manage-note')}</p>
</section>
<section class="card guide-step" id="allow">
  {sh(5, 'setup-allow-title', 'todo')}
  <p>{t(lang, 'setup-allow-intro')}</p>
  <h3>{t(lang, 'servers-unallowed-title')}</h3>
  <ul style="list-style:none;padding:0">
    <li class="danger-row" style="border-color:var(--color-border)"><p><strong>Acme Team</strong><br><span class="mono small muted">1187263540912837465</span></p>
    {form_open('/console/w/' + WS_ID + '/servers')}<input type="hidden" name="guild_id" value="1187263540912837465"><button class="btn btn--primary btn--small" type="submit" formaction="servers.html" formmethod="get">{t(lang, 'servers-allow-submit')}</button></form></li>
  </ul>
  <p class="small"><a href="servers.html#add">{t(lang, 'servers-add-title')}</a></p>
</section>
<section class="card guide-step" id="agent">
  {sh(6, 'setup-agent-title', 'todo')}
  <p>{t(lang, 'setup-agent-intro')}</p>
  <p><a class="btn" href="agent-new.html">{t(lang, 'setup-step-agent-action')}</a></p>
</section>
<section class="card guide-step" id="bind">
  {sh(7, 'setup-bind-title', 'todo')}
  <ol><li>{t(lang, 'setup-bind-1')}</li><li>{t(lang, 'setup-bind-2')}<pre class="code">/agent bind agent:writer</pre></li><li>{t(lang, 'setup-bind-3')}</li></ol>
  <p class="muted small">{t(lang, 'setup-bind-who')}</p>
</section>
</div>"""
    page("setup.html", t(lang, "setup-title"), body, active="setup", setup="3/6",
         note="guide steps 1–7 map onto the 6 checklist items (steps 1 and 3 both count as item 1).")


def token_form(lang, error=None, replace=False):
    err_html, cls, aria = "", "", ' aria-describedby="token-hint"'
    summary = ""
    if error:
        err_html = f'<p class="field-error" id="token-error">{error}</p>'
        cls = " field--error"
        aria = ' aria-invalid="true" aria-describedby="token-hint token-error"'
        summary = f"""<div class="error-summary" role="alert" tabindex="-1"><h2>{t(lang, 'common-error-summary', count=1)}</h2>
<ul><li><a href="#token-input">{error}</a></li></ul></div>"""
    submit = t(lang, "bot-replace-submit" if replace else "bot-register-submit")
    hint = f'<p class="muted small">{t(lang, "bot-replace-hint")}</p>' if replace else ""
    return f"""{summary}{form_open('/console/w/' + WS_ID + '/bot', ' data-busy="' + t(lang, 'bot-submit-busy') + '"')}
  <div class="field{cls}">
    <label for="token-input">{t(lang, 'bot-field-token')}</label>
    <p class="hint" id="token-hint">{t(lang, 'bot-field-token-hint')}</p>
    {err_html}
    <input class="input input--mono" id="token-input" name="token" type="password" autocomplete="off" spellcheck="false"{aria}>
  </div>
  {hint}
  <div class="btn-row"><button class="btn btn--primary" type="submit" formaction="bot.html" formmethod="get">{submit}</button></div>
</form>"""


def trouble(lang):
    items = "".join(f"<li>{t(lang, 'bot-trouble-' + k)}</li>" for k in
                    ["status", "intent", "server", "bind", "mention", "agent", "quota"])
    return f"""<details class="disclosure" id="trouble"><summary>{t(lang, 'bot-trouble-title')}</summary>
<div class="disclosure-body"><p>{t(lang, 'bot-trouble-intro')}</p><ol>{items}</ol></div></details>"""


def bot_status_card(lang, tone, status_key, intent_on=True, last="2026-11-01 08:42 UTC"):
    intent = badge("success", t(lang, "bot-intent-on")) if intent_on else badge("warning", t(lang, "bot-intent-off"))
    return f"""<section class="card" aria-labelledby="bot-h" style="margin-bottom:var(--space-5)">
  <div class="card-title"><div class="identity"><span class="avatar" aria-hidden="true">AH</span><div><h2 id="bot-h" style="margin:0">{BOT}</h2><span class="muted">{BOT_HANDLE}</span></div></div>
  {badge(tone, t(lang, status_key))}</div>
  <dl class="kv">
    <dt>{t(lang, 'bot-status-label')}</dt><dd>{badge(tone, t(lang, status_key))}</dd>
    <dt>{t(lang, 'bot-token-label')}</dt><dd class="mono">MTMw••••••••••••••k9Qx</dd>
    <dt>{t(lang, 'bot-user-id')}</dt><dd class="mono">{BOT_ID}</dd>
    <dt>{t(lang, 'bot-app-id')}</dt><dd class="mono">{APP_ID}</dd>
    <dt>{t(lang, 'bot-last-connected')}</dt><dd>{last}</dd>
    <dt id="intent">{t(lang, 'bot-intent-label')}</dt><dd><div class="btn-row">{intent}
      {form_open('/console/w/' + WS_ID + '/bot/recheck', ' class="inline"')}<button class="btn btn--small" type="submit" formaction="bot.html" formmethod="get">{t(lang, 'bot-recheck')}</button></form></div></dd>
  </dl>
</section>"""


def invite_section(lang):
    return f"""<section class="card" id="invite" aria-labelledby="invite-h" style="margin-bottom:var(--space-5)">
  <h2 id="invite-h">{t(lang, 'setup-invite-title')}</h2>
  <p>{t(lang, 'setup-invite-intro')}</p>
  <div class="field">
    <label for="invite-url">{t(lang, 'setup-invite-url-label')}</label>
    <div class="copy-field"><input class="input" id="invite-url" readonly value="{INVITE}">
    <a class="btn" href="{INVITE}" target="_blank" rel="noopener">{t(lang, 'setup-invite-open')}<span class="visually-hidden"> {t(lang, 'common-opens-new-tab')}</span></a></div>
  </div>
  <p class="muted small">{t(lang, 'setup-invite-manage-note')}</p>
</section>"""


def build_bot_pages():
    lang = "en"
    body = f"""
{head(t(lang, 'bot-title'), t(lang, 'bot-intro'))}
<p>{badge('neutral', t(lang, 'bot-status-none'))} · <a href="setup.html#create">{t(lang, 'bot-first-time')}</a></p>
<section class="card narrow" id="token">
  {token_form(lang, error=t(lang, 'bot-error-token-invalid'))}
</section>"""
    page("bot-empty.html", t(lang, "bot-title"), body, active="bot", setup="0/6",
         bot_tone="neutral", bot_label=t(lang, "bot-status-none"),
         note="not registered; Discord rejected the pasted token (field not refilled).")

    body = f"""
{head(t(lang, 'bot-title'))}
{bot_status_card(lang, 'success', 'bot-status-connected')}
{invite_section(lang)}
<section class="card narrow" id="token" aria-labelledby="replace-h" style="margin-bottom:var(--space-5)">
  <h2 id="replace-h">{t(lang, 'bot-replace-title')}</h2>
  {token_form(lang, replace=True)}
</section>
{trouble(lang)}
<p><a class="btn btn--small" href="#remove">{t(lang, 'bot-remove-link')}</a></p>"""
    page("bot.html", t(lang, "bot-title"), body, active="bot",
         note="connected. “Remove bot” goes to a generic confirm page (see agent-delete.html for the pattern).")

    body = f"""
{head(t(lang, 'bot-title'))}
<div class="alerts">{flash('warning', t(lang, 'bot-flash-registered-intent-missing', name=BOT))}
{alert('warning', t(lang, 'alert-intent-missing-title'), t(lang, 'alert-intent-missing'), (t(lang, 'alert-intent-missing-action'), 'setup.html#intent'))}</div>
{bot_status_card(lang, 'warning', 'bot-status-intent', intent_on=False, last=t(lang, 'common-never'))}
{trouble(lang)}"""
    page("bot-intent.html", t(lang, "bot-title"), body, active="bot", setup="1/6",
         bot_tone="warning", bot_label=t(lang, "bot-status-intent"),
         note="token valid but Message Content Intent is off (application flags / gateway close 4014).")

    body = f"""
{head(t(lang, 'bot-title'))}
<div class="alerts">{alert('danger', t(lang, 'alert-bot-invalid-title'), t(lang, 'alert-bot-invalid'), (t(lang, 'alert-bot-invalid-action'), '#token'))}</div>
{bot_status_card(lang, 'danger', 'bot-status-invalid', last='2026-10-29 23:10 UTC')}
<section class="card narrow" id="token" aria-labelledby="replace-h">
  <h2 id="replace-h">{t(lang, 'bot-replace-title')}</h2>
  {token_form(lang, replace=True)}
</section>"""
    page("bot-invalid.html", t(lang, "bot-title"), body, active="bot",
         bot_tone="danger", bot_label=t(lang, "bot-status-invalid"),
         note="token revoked after registration (gateway close 4004); no retry until a new token is pasted.")


def build_servers():
    lang = "en"
    invite_g = INVITE + "&amp;guild_id=1209384756102938475&amp;disable_guild_select=true"
    body = f"""
{head(t(lang, 'servers-title'))}
<div class="alerts">{flash('success', t(lang, 'servers-flash-added'))}</div>
<section aria-labelledby="allowed-h" style="margin-bottom:var(--space-6)">
  <h2 id="allowed-h">{t(lang, 'servers-allowed-title')}</h2>
  <p class="muted">{t(lang, 'servers-allowed-intro')}</p>
  <div class="table-wrap"><table class="table table--stack">
    <thead><tr><th scope="col">{t(lang, 'servers-col-name')}</th><th scope="col">{t(lang, 'servers-col-id')}</th><th scope="col">{t(lang, 'servers-col-status')}</th><th scope="col"><span class="visually-hidden">{t(lang, 'servers-col-actions')}</span></th></tr></thead>
    <tbody>
      <tr><th scope="row">Acme Team</th><td class="mono" data-label="{t(lang, 'servers-col-id')}">1187263540912837465</td><td data-label="{t(lang, 'servers-col-status')}">{badge('success', t(lang, 'servers-bot-present'))}</td>
        <td class="actions"><a class="btn btn--small" href="#">{t(lang, 'common-remove')}</a></td></tr>
      <tr><th scope="row">{t(lang, 'servers-name-unknown')}</th><td class="mono" data-label="{t(lang, 'servers-col-id')}">1209384756102938475</td><td data-label="{t(lang, 'servers-col-status')}">{badge('warning', t(lang, 'servers-bot-missing-badge'))}<span class="sub">{t(lang, 'servers-bot-missing')}</span></td>
        <td class="actions"><div class="btn-row"><a class="btn btn--small btn--primary" href="{invite_g}" target="_blank" rel="noopener">{t(lang, 'servers-invite-to-server')}</a><a class="btn btn--small" href="#">{t(lang, 'common-remove')}</a></div></td></tr>
    </tbody></table></div>
</section>
<section class="card" aria-labelledby="unallowed-h" style="margin-bottom:var(--space-6)">
  <h2 id="unallowed-h">{t(lang, 'servers-unallowed-title')}</h2>
  <p class="muted">{t(lang, 'servers-unallowed-hint')}</p>
  <div class="danger-row"><p><strong>Mei's Test Server</strong><br><span class="mono small muted">1098273645019283746</span></p>
  {form_open('/console/w/' + WS_ID + '/servers')}<input type="hidden" name="guild_id" value="1098273645019283746"><button class="btn btn--primary btn--small" type="submit">{t(lang, 'servers-allow-submit')}</button></form></div>
</section>
<section class="card narrow" id="add" aria-labelledby="add-h" style="margin-bottom:var(--space-6)">
  <h2 id="add-h">{t(lang, 'servers-add-title')}</h2>
  {form_open('/console/w/' + WS_ID + '/servers')}
    <div class="field">
      <label for="guild_id">{t(lang, 'servers-field-id')}</label>
      <p class="hint" id="guild-hint">{t(lang, 'servers-field-id-hint')}</p>
      <input class="input input--mono input--short" id="guild_id" name="guild_id" inputmode="numeric" autocomplete="off" aria-describedby="guild-hint">
    </div>
    <button class="btn" type="submit">{t(lang, 'servers-add-submit')}</button>
  </form>
</section>
<section aria-labelledby="roles-h">
  <h2 id="roles-h">{t(lang, 'roles-title')}</h2>
  <p class="muted narrow">{t(lang, 'roles-intro')}</p>
  <div class="table-wrap" style="margin-bottom:var(--space-4)"><table class="table table--stack">
    <thead><tr><th scope="col">{t(lang, 'roles-col-name')}</th><th scope="col">{t(lang, 'roles-col-id')}</th><th scope="col">{t(lang, 'roles-col-server')}</th><th scope="col"><span class="visually-hidden">{t(lang, 'servers-col-actions')}</span></th></tr></thead>
    <tbody><tr><th scope="row">Moderators</th><td class="mono" data-label="{t(lang, 'roles-col-id')}">1187263999912837001</td><td data-label="{t(lang, 'roles-col-server')}">Acme Team</td>
      <td class="actions">{form_open('#', ' class="inline"')}<button class="btn btn--small" type="submit">{t(lang, 'common-remove')}</button></form></td></tr></tbody>
  </table></div>
  {form_open('/console/w/' + WS_ID + '/roles', ' class="narrow"')}
    <div class="field">
      <label for="role_id">{t(lang, 'roles-field-id')}</label>
      <p class="hint" id="role-hint">{t(lang, 'roles-field-id-hint')}</p>
      <input class="input input--mono input--short" id="role_id" name="role_id" inputmode="numeric" autocomplete="off" aria-describedby="role-hint">
    </div>
    <button class="btn" type="submit">{t(lang, 'roles-add-submit')}</button>
  </form>
</section>"""
    page("servers.html", t(lang, "servers-title"), body, active="servers",
         note="one allowed server with the bot, one without; the bot also sits in a server that isn't allowed yet.")


AGENTS = [
    # name, slug, model, effort, network, status, cost
    ("Translator", "translator", "claude-haiku-4-5", "low", "none", "model", "$0.00"),
    ("Ops Assistant", "ops", "claude-opus-5-5", "medium", "none", "active", "$13.30"),
    ("Research Bot", "research", "claude-sonnet-5-5", "xhigh", "egress", "disabled", "$0.00"),
    ("Writing Helper", "writer", "claude-sonnet-5-5", "high", "egress", "active", "$21.80"),
]


def build_agents():
    lang = "en"
    rows = []
    for name, slug, model, effort, net, status, cost in AGENTS:
        b = {"active": badge("success", t(lang, "agents-status-active")),
             "disabled": badge("neutral", t(lang, "agents-status-disabled")),
             "model": badge("danger", t(lang, "agents-status-model-unavailable"))}[status]
        toggle = t(lang, "agents-enable") if status == "disabled" else t(lang, "agents-disable")
        netl = t(lang, "agents-network-egress-short" if net == "egress" else "agents-network-none-short")
        rows.append(f"""<tr>
<th scope="row"><a href="agent-edit.html">{name}</a><span class="sub mono">{t(lang, 'agents-id-label')}: {slug}</span></th>
<td data-label="{t(lang, 'agents-col-model')}"><span class="mono small">{model}</span><span class="sub">{t(lang, 'agents-effort-' + effort)}</span></td>
<td data-label="{t(lang, 'agents-col-network')}">{netl}</td>
<td data-label="{t(lang, 'agents-col-status')}">{b}</td>
<td class="r num" data-label="{t(lang, 'agents-col-cost')}">{cost}</td>
<td class="actions"><div class="btn-row"><a class="btn btn--small" href="agent-edit.html">{t(lang, 'common-edit')}<span class="visually-hidden"> {name}</span></a>
{form_open('/console/w/' + WS_ID + '/agents/' + slug + ('/enable' if status == 'disabled' else '/disable'), ' class="inline"')}<button class="btn btn--small btn--ghost" type="submit">{toggle}<span class="visually-hidden"> {name}</span></button></form></div></td>
</tr>""")
    body = f"""
{head(t(lang, 'agents-title'), None, (t(lang, 'agents-new-button'), 'agent-new.html'))}
<div class="alerts">{flash('success', t(lang, 'agents-flash-disabled', name='Research Bot') + ' ' + form_open('#', ' class="inline"') + '<button class="btn btn--small" type="submit">' + t(lang, 'agents-enable') + '</button></form>')}</div>
<div class="table-wrap"><table class="table table--stack">
<thead><tr><th scope="col">{t(lang, 'agents-col-agent')}</th><th scope="col">{t(lang, 'agents-col-model')}</th><th scope="col">{t(lang, 'agents-col-network')}</th><th scope="col">{t(lang, 'agents-col-status')}</th><th scope="col" class="r">{t(lang, 'agents-col-cost')}</th><th scope="col"><span class="visually-hidden">{t(lang, 'agents-col-actions')}</span></th></tr></thead>
<tbody>{''.join(rows)}</tbody></table></div>"""
    page("agents.html", t(lang, "agents-title"), body, active="agents",
         note="agents with problems sort first; disable is a direct POST with an undo button in the flash.")

    body = f"""
{head(t(lang, 'agents-title'))}
<section class="card narrow" style="text-align:center;padding:var(--space-7) var(--space-5)">
  <h2>{t(lang, 'agents-empty-title')}</h2>
  <p class="muted">{t(lang, 'agents-empty-body')}</p>
  <a class="btn btn--primary" href="agent-new.html">{t(lang, 'agents-empty-action')}</a>
</section>"""
    page("agents-empty.html", t(lang, "agents-title"), body, active="agents", setup="4/6")


MODELS = [("claude-opus-5-5", "15", "75"), ("claude-sonnet-5-5", "3", "15"), ("claude-haiku-5-5", "1", "5")]


def agent_form(lang, *, edit=False, errors=None, values=None):
    errors = errors or {}
    v = values or {}

    def field_attrs(name):
        if name in errors:
            return ' aria-invalid="true"', f' aria-describedby="{name}-hint {name}-error"', " field--error", f'<p class="field-error" id="{name}-error">{errors[name]}</p>'
        return "", f' aria-describedby="{name}-hint"', "", ""

    summary = ""
    if errors:
        lis = "".join(f'<li><a href="#{k}">{msg}</a></li>' for k, msg in errors.items())
        summary = f"""<div class="error-summary" role="alert" tabindex="-1"><h2>{t(lang, 'common-error-summary', count=len(errors))}</h2><ul>{lis}</ul></div>"""

    inv, desc, fcls, ferr = field_attrs("name")
    name_f = f"""<div class="field{fcls}"><label for="name">{t(lang, 'agents-field-name')}</label>
<p class="hint" id="name-hint">{t(lang, 'agents-field-name-hint', max=80)}</p>{ferr}
<input class="input" id="name" name="name" maxlength="80" value="{v.get('name', '')}"{inv}{desc}></div>"""

    inv, desc, fcls, ferr = field_attrs("slug")
    warn = f'<p class="hint">{t(lang, "agents-slug-change-warning")}</p>' if edit else ""
    slug_f = f"""<div class="field{fcls}"><label for="slug">{t(lang, 'agents-field-slug')}</label>
<p class="hint" id="slug-hint">{t(lang, 'agents-field-slug-hint')}</p>{ferr}
<input class="input input--mono input--short" id="slug" name="slug" maxlength="63" autocapitalize="off" autocomplete="off" spellcheck="false" value="{v.get('slug', '')}"{inv}{desc}>{warn}</div>"""

    inv, desc, fcls, ferr = field_attrs("model")
    opts = f'<option value="">{t(lang, "agents-model-placeholder")}</option>' + "".join(
        f'<option value="{m}"{" selected" if v.get("model") == m else ""}>{m} — {t(lang, "agents-model-price", input=i, output=o)}</option>'
        for m, i, o in MODELS)
    model_f = f"""<div class="field{fcls}"><label for="model">{t(lang, 'agents-field-model')}</label>
<p class="hint" id="model-hint">{t(lang, 'agents-field-model-hint')}</p>{ferr}
<select class="select" id="model" name="model"{inv}{desc}>{opts}</select></div>"""

    eff = v.get("effort", "medium")
    choices = "".join(
        f"""<label class="choice"><input type="radio" name="effort" value="{e}"{" checked" if e == eff else ""}>
<span><span class="choice-title">{t(lang, 'agents-effort-' + e)}</span><span class="choice-hint">{t(lang, 'agents-effort-' + e + '-hint')}</span></span></label>"""
        for e in ["low", "medium", "high", "xhigh", "max"])
    effort_f = f"""<fieldset aria-describedby="effort-hint"><legend>{t(lang, 'agents-field-effort')}</legend>
<p class="hint muted small" id="effort-hint">{t(lang, 'agents-field-effort-hint')}</p><div class="choice-grid">{choices}</div></fieldset>"""

    instr_f = f"""<div class="field"><label for="instructions">{t(lang, 'agents-field-instructions')} <span class="req">({t(lang, 'common-optional')})</span></label>
<p class="hint" id="instructions-hint">{t(lang, 'agents-field-instructions-hint', max='32,000')}</p>
<textarea class="textarea" id="instructions" name="instructions" rows="12" aria-describedby="instructions-hint">{v.get('instructions', '')}</textarea></div>"""

    net = v.get("network", "none")
    net_f = f"""<fieldset><legend>{t(lang, 'agents-field-network')}</legend>
<label class="choice"><input type="radio" name="network" value="none"{" checked" if net == "none" else ""}><span><span class="choice-title">{t(lang, 'agents-network-none')}</span><span class="choice-hint">{t(lang, 'agents-network-none-hint')}</span></span></label>
<label class="choice"><input type="radio" name="network" value="egress"{" checked" if net == "egress" else ""}><span><span class="choice-title">{t(lang, 'agents-network-egress')}</span><span class="choice-hint">{t(lang, 'agents-network-egress-warning')}</span></span></label></fieldset>"""

    conn_f = f"""<fieldset><legend>{t(lang, 'agents-field-connectors')} <span class="req">({t(lang, 'common-optional')})</span></legend>
<label class="choice"><input type="checkbox" name="connectors" value="gdrive"{" checked" if v.get("gdrive") else ""}><span><span class="choice-title">{t(lang, 'agents-connector-gdrive')}</span><span class="choice-hint">{t(lang, 'agents-connector-gdrive-hint')}</span></span></label></fieldset>"""

    def res(name, key, default, mx, mode):
        return f"""<div class="field"><label for="{name}">{t(lang, key)} <span class="req">({t(lang, 'common-optional')})</span></label>
<p class="hint" id="{name}-hint">{t(lang, 'agents-resource-hint', default=default, max=mx)}</p>
<input class="input input--short num" id="{name}" name="{name}" inputmode="{mode}" aria-describedby="{name}-hint"></div>"""

    adv = f"""<details class="disclosure"><summary>{t(lang, 'agents-section-advanced')}</summary><div class="disclosure-body">
{res('cpus', 'agents-field-cpus', '1.0', '2.0', 'decimal')}{res('memory_mb', 'agents-field-memory', '2048', '4096', 'numeric')}{res('pids', 'agents-field-pids', '512', '1024', 'numeric')}
</div></details>"""

    submit = t(lang, "agents-edit-submit" if edit else "agents-create-submit")
    action = "/console/w/" + WS_ID + ("/agents/writer" if edit else "/agents")
    return f"""{summary}{form_open(action, ' class="form"')}
<h2 class="visually-hidden">{t(lang, 'agents-section-basics')}</h2>
{name_f}{slug_f}
<div class="form-section"><h2>{t(lang, 'agents-section-behavior')}</h2>{model_f}{effort_f}{instr_f}</div>
<div class="form-section"><h2>{t(lang, 'agents-section-access')}</h2>{net_f}{conn_f}</div>
{adv}
<div class="btn-row"><button class="btn btn--primary" type="submit" formaction="agents.html" formmethod="get">{submit}</button><a class="btn btn--ghost" href="agents.html">{t(lang, 'common-cancel')}</a></div>
</form>"""


def build_agent_forms():
    lang = "en"
    errs = {
        "slug": t(lang, "agents-error-slug-taken", slug="writer"),
        "model": t(lang, "agents-error-model-required"),
    }
    vals = {"name": "Writing Helper 2", "slug": "writer", "instructions": "You help draft and edit documents.\nAnswer in the language of the question."}
    body = f"""{head(t(lang, 'agents-create-title'))}{agent_form(lang, errors=errs, values=vals)}"""
    page("agent-new.html", t(lang, "agents-create-title"), body, active="agents",
         note="submitted with a duplicate ID and no model: 422, error summary focused, input kept.")

    vals = {"name": "Writing Helper", "slug": "writer", "model": "claude-sonnet-5-5", "effort": "high",
            "network": "egress", "gdrive": False,
            "instructions": "You are the writing assistant for Acme Studio.\nHelp draft, edit and translate documents. Keep answers concise.\nAsk before rewriting more than one paragraph."}
    body = f"""{head(t(lang, 'agents-edit-title', name='Writing Helper'), t(lang, 'agents-meta-updated', date='2026-10-30', name=USER))}
<div class="alerts">{flash('success', t(lang, 'agents-flash-saved'))}</div>
{agent_form(lang, edit=True, values=vals)}
<section class="danger-zone narrow" aria-labelledby="danger-h" style="margin-top:var(--space-6)">
  <h2 id="danger-h">{t(lang, 'agents-danger-title')}</h2>
  <div class="danger-row"><p>{t(lang, 'agents-danger-disable-hint')}</p>{form_open('/console/w/' + WS_ID + '/agents/writer/disable', ' class="inline"')}<button class="btn" type="submit">{t(lang, 'agents-disable')}</button></form></div>
  <div class="danger-row"><p>{t(lang, 'agents-danger-delete-hint')}</p><a class="btn btn--danger" href="agent-delete.html">{t(lang, 'agents-delete-link')}</a></div>
</section>"""
    page("agent-edit.html", t(lang, "agents-edit-title", name="Writing Helper"), body, active="agents",
         note="after a successful save (PRG + flash).")

    cons = "".join(f"<li>{x}</li>" for x in [
        t(lang, "agents-delete-consequence-bindings", count=2),
        t(lang, "agents-delete-consequence-schedules", count=1),
        t(lang, "agents-delete-consequence-history"),
        t(lang, "agents-delete-consequence-drive"),
        t(lang, "agents-delete-consequence-files"),
    ])
    body = f"""
<div class="narrow">
<h1>{t(lang, 'agents-delete-title', name='Writing Helper')}</h1>
<div class="error-summary" role="alert" tabindex="-1"><h2>{t(lang, 'common-error-summary', count=1)}</h2><ul><li><a href="#confirm">{t(lang, 'agents-delete-error-mismatch', slug='writer')}</a></li></ul></div>
<p>{t(lang, 'agents-delete-intro')}</p>
<ul class="consequences">{cons}</ul>
<p class="muted">{t(lang, 'agents-delete-running')} {t(lang, 'agents-delete-keeps-usage')}</p>
{form_open('/console/w/' + WS_ID + '/agents/writer/delete')}
  <div class="field field--error">
    <label for="confirm">{t(lang, 'agents-delete-confirm-label', slug='<code>writer</code>')}</label>
    <p class="field-error" id="confirm-error">{t(lang, 'agents-delete-error-mismatch', slug='writer')}</p>
    <input class="input input--mono input--short" id="confirm" name="confirm" autocomplete="off" spellcheck="false" aria-invalid="true" aria-describedby="confirm-error" value="Writer">
  </div>
  <div class="btn-row"><button class="btn btn--danger" type="submit" formaction="agents.html" formmethod="get">{t(lang, 'agents-delete-submit', slug='writer')}</button><a class="btn btn--ghost" href="agent-edit.html">{t(lang, 'common-cancel')}</a></div>
</form>
</div>"""
    page("agent-delete.html", t(lang, "agents-delete-title", name="Writing Helper"), body, active="agents",
         note="generic confirm template; here the typed ID didn't match (case-sensitive).")


def build_usage():
    lang = "en"
    months = "".join(f'<option value="{m}"{" selected" if m == "2026-11" else ""}>{m}</option>' for m in ["2026-11", "2026-10", "2026-09"])
    rows = [
        ("Writing Helper", "writer", "412", ("1.2M", "1,204,331"), ("210K", "210,448"), ("90K", "90,112"), ("3.1M", "3,104,220"), "$21.80"),
        ("Ops Assistant", "ops", "198", ("640K", "640,019"), ("95K", "95,210"), ("40K", "40,006"), ("1.4M", "1,402,551"), "$13.30"),
        (t(lang, "usage-deleted-agent", key="a1b2c3"), None, "31", ("402K", "402,113"), ("38K", "38,220"), ("0", "0"), ("0", "0"), "$6.00"),
        ("Translator", "translator", "3", ("2.1K", "2,104"), ("410", "410"), ("0", "0"), ("0", "0"), "< $0.01"),
    ]

    def ab(x):
        return f'<abbr title="{x[1]}">{x[0]}</abbr>'

    trs = "".join(f"""<tr><th scope="row">{n}{f'<span class="sub mono">{s}</span>' if s else ''}</th>
<td class="r num">{c}</td><td class="r num">{ab(i)}</td><td class="r num">{ab(o)}</td><td class="r num">{ab(cw)}</td><td class="r num">{ab(cr)}</td><td class="r num">{cost}</td></tr>"""
                  for n, s, c, i, o, cw, cr, cost in rows)
    body = f"""
{head(t(lang, 'usage-title'))}
<div class="alerts">{alert('warning', t(lang, 'alert-quota-warning-title', percent=82), t(lang, 'alert-quota-warning', remaining='$8.90', quota='$50.00', resetDate='2026-12-01'))}</div>
<form method="get" action="usage.html" class="btn-row" style="margin-bottom:var(--space-5)">
  <a class="btn btn--small" href="usage.html">‹ {t(lang, 'usage-prev-month')}</a>
  <label for="month" class="visually-hidden">{t(lang, 'usage-month-label')}</label>
  <select class="select" id="month" name="month" style="width:auto">{months}</select>
  <button class="btn btn--small" type="submit">{t(lang, 'usage-month-submit')}</button>
  <span class="btn btn--small" aria-disabled="true">{t(lang, 'usage-next-month')} ›</span>
</form>
<section class="card" aria-labelledby="quota-h" style="margin-bottom:var(--space-5)">
  <h2 id="quota-h">{t(lang, 'usage-quota-title')}</h2>
  {quota_block(lang, '$41.10', '$50.00', '$8.90', 82, '2026-12-01', tone='warning')}
</section>
<section aria-labelledby="by-agent-h">
  <h2 id="by-agent-h">{t(lang, 'usage-by-agent')}</h2>
  <div class="table-wrap" role="region" aria-label="{t(lang, 'usage-table-label', month='2026-11')}" tabindex="0">
  <table class="table table--sticky">
    <thead><tr><th scope="col">{t(lang, 'usage-col-agent')}</th><th scope="col" class="r">{t(lang, 'usage-col-calls')}</th><th scope="col" class="r">{t(lang, 'usage-col-input')}</th><th scope="col" class="r">{t(lang, 'usage-col-output')}</th><th scope="col" class="r">{t(lang, 'usage-col-cache-write')}</th><th scope="col" class="r">{t(lang, 'usage-col-cache-read')}</th><th scope="col" class="r">{t(lang, 'usage-col-cost')}</th></tr></thead>
    <tbody>{trs}</tbody>
    <tfoot><tr><th scope="row">{t(lang, 'usage-total')}</th><td class="r num">644</td><td class="r num"><abbr title="2,248,567">2.2M</abbr></td><td class="r num"><abbr title="344,288">344K</abbr></td><td class="r num"><abbr title="130,118">130K</abbr></td><td class="r num"><abbr title="4,506,771">4.5M</abbr></td><td class="r num">$41.10</td></tr></tfoot>
  </table></div>
  <p class="muted small" style="margin-top:var(--space-3)">{t(lang, 'usage-note')} {t(lang, 'common-usd-note')} {t(lang, 'common-utc-note')}</p>
</section>"""
    page("usage.html", t(lang, "usage-title"), body, active="usage",
         note="current month; the quota bar only appears for the current month. Past months show the total only.")


MEMBERS = [
    ("Mei Chen", "@meichen", "284019573920184321", "owner", "2026-10-28", True),
    ("Ken Watanabe", "@kenw", "301928475610293847", "admin", "2026-10-29", False),
    (None, None, "412093847561029384", "admin", "2026-10-31", False),
]


def build_members(owner=True):
    lang = "en"
    rows = []
    for name, handle, uid, role, joined, me in MEMBERS:
        disp = name or t(lang, "members-not-signed-in")
        who = f'<div class="identity"><span class="avatar avatar--sm" aria-hidden="true">{(name or "?")[0]}</span><div><strong>{disp}</strong>{" " + badge("outline", t(lang, "common-you")) if me else ""}<span class="sub">{handle or ""}</span></div></div>'
        rb = badge("info", t(lang, "members-role-owner")) if role == "owner" else badge("neutral", t(lang, "members-role-admin"))
        if owner:
            if me:
                act = f'<span class="small muted">{t(lang, "members-last-owner-note")}</span>'
                role_cell = rb
            else:
                sel = f"""{form_open('#', ' class="btn-row"')}<label class="visually-hidden" for="role-{uid}">{t(lang, 'members-change-role', name=disp)}</label>
<select class="select" id="role-{uid}" name="role" style="width:auto"><option value="admin"{" selected" if role == "admin" else ""}>{t(lang, 'members-role-admin')}</option><option value="owner">{t(lang, 'members-role-owner')}</option></select>
<button class="btn btn--small" type="submit">{t(lang, 'members-change-role-submit')}</button></form>"""
                role_cell = sel
                act = f'<a class="btn btn--small" href="#">{t(lang, "common-remove")}<span class="visually-hidden"> {disp}</span></a>'
            rows.append(f"""<tr><th scope="row">{who}</th><td class="mono small" data-label="{t(lang, 'members-col-id')}">{uid}</td><td data-label="{t(lang, 'members-col-role')}">{role_cell}</td><td data-label="{t(lang, 'members-col-joined')}">{joined}</td><td class="actions">{act}</td></tr>""")
        else:
            rows.append(f"""<tr><th scope="row">{who}</th><td class="mono small" data-label="{t(lang, 'members-col-id')}">{uid}</td><td data-label="{t(lang, 'members-col-role')}">{rb}</td><td data-label="{t(lang, 'members-col-joined')}">{joined}</td></tr>""")
    act_th = f'<th scope="col"><span class="visually-hidden">{t(lang, "members-col-actions")}</span></th>' if owner else ""
    add = f"""<section class="card narrow" aria-labelledby="add-h" style="margin-top:var(--space-5)">
  <h2 id="add-h">{t(lang, 'members-add-title')}</h2>
  {form_open('/console/w/' + WS_ID + '/members')}
    <div class="field"><label for="user_id">{t(lang, 'members-field-id')}</label>
      <p class="hint" id="user-hint">{t(lang, 'members-field-id-hint')}</p>
      <input class="input input--mono input--short" id="user_id" name="user_id" inputmode="numeric" autocomplete="off" aria-describedby="user-hint"></div>
    <button class="btn btn--primary" type="submit">{t(lang, 'members-add-submit')}</button>
  </form>
</section>""" if owner else ""
    ro = "" if owner else f'<div class="alerts">{alert("info", None, t(lang, "members-admin-readonly"))}</div>'
    body = f"""
{head(t(lang, 'members-title'), t(lang, 'members-intro'))}
{ro}
<div class="table-wrap"><table class="table table--stack">
<thead><tr><th scope="col">{t(lang, 'members-col-member')}</th><th scope="col">{t(lang, 'members-col-id')}</th><th scope="col">{t(lang, 'members-col-role')}</th><th scope="col">{t(lang, 'members-col-joined')}</th>{act_th}</tr></thead>
<tbody>{''.join(rows)}</tbody></table></div>
<dl class="kv small" style="margin-top:var(--space-4)"><dt>{t(lang, 'members-role-owner')}</dt><dd>{t(lang, 'members-role-owner-hint')}</dd><dt>{t(lang, 'members-role-admin')}</dt><dd>{t(lang, 'members-role-admin-hint')}</dd></dl>
{add}
<p class="muted small" style="margin-top:var(--space-4)">{t(lang, 'members-discord-admin-note')}</p>"""
    if owner:
        page("members.html", t(lang, "members-title"), body, active="members",
             note="owner view. The third member was added by ID and hasn't signed in yet.")
    else:
        body = body.replace("Mei Chen</strong> " + badge("outline", t(lang, "common-you")), "Mei Chen</strong>")
        body = body.replace("Ken Watanabe</strong>", "Ken Watanabe</strong> " + badge("outline", t(lang, "common-you")))
        page("members-admin.html", t(lang, "members-title"), body, active="members",
             note="admin view (signed in as Ken): read-only, no add form, no actions column.")


def build_settings():
    lang = "en"
    body = f"""
{head(t(lang, 'settings-title'))}
<section class="card narrow" aria-labelledby="general-h" style="margin-bottom:var(--space-5)">
  <h2 id="general-h">{t(lang, 'settings-general')}</h2>
  {form_open('/console/w/' + WS_ID + '/settings')}
    <div class="field"><label for="ws-name">{t(lang, 'settings-field-name')}</label>
      <p class="hint" id="ws-name-hint">{t(lang, 'workspaces-field-name-hint', max=60)}</p>
      <input class="input" id="ws-name" name="name" maxlength="60" value="{WS}" aria-describedby="ws-name-hint"></div>
    <button class="btn" type="submit">{t(lang, 'common-save')}</button>
  </form>
  <dl class="kv" style="margin-top:var(--space-5)">
    <dt>{t(lang, 'settings-workspace-id')}</dt><dd><span class="mono small">{WS_ID}</span><br><span class="muted small">{t(lang, 'settings-workspace-id-hint')}</span></dd>
    <dt>{t(lang, 'settings-created')}</dt><dd>2026-10-28</dd>
  </dl>
</section>
<section class="card narrow" aria-labelledby="limits-h" style="margin-bottom:var(--space-5)">
  <h2 id="limits-h">{t(lang, 'settings-limits')}</h2>
  <dl class="kv"><dt>{t(lang, 'settings-limit-quota')}</dt><dd class="num">$50.00</dd><dt>{t(lang, 'settings-limit-concurrency')}</dt><dd class="num">2</dd></dl>
  <p class="muted small" style="margin-top:var(--space-3)">{t(lang, 'settings-limits-note')}</p>
</section>
<section class="danger-zone narrow" aria-labelledby="danger-h">
  <h2 id="danger-h">{t(lang, 'settings-danger-title')}</h2>
  <div class="danger-row"><p>{t(lang, 'settings-delete-hint')}</p><a class="btn btn--danger" href="workspace-delete.html">{t(lang, 'settings-delete-link')}</a></div>
</section>
<p class="muted small" style="margin-top:var(--space-4)">Admin view: name field read-only, danger zone replaced by “{t(lang, 'settings-delete-owner-only')}”</p>"""
    page("settings.html", t(lang, "settings-title"), body, active="settings", note="owner view.")

    cons = "".join(f"<li>{t(lang, k)}</li>" for k in ["delete-consequence-bot", "delete-consequence-data", "delete-consequence-members", "delete-consequence-usage"])
    body = f"""
<div class="narrow">
<h1>{t(lang, 'delete-title', name=WS)}</h1>
<div class="alerts">{alert('danger', None, t(lang, 'delete-intro'))}</div>
<ul class="consequences">{cons}</ul>
{form_open('/console/w/' + WS_ID + '/delete')}
  <div class="field">
    <label for="confirm_name">{t(lang, 'delete-confirm-label', name='<strong>' + WS + '</strong>')}</label>
    <input class="input" id="confirm_name" name="confirm_name" autocomplete="off" spellcheck="false">
  </div>
  <div class="btn-row"><button class="btn btn--danger" type="submit" formaction="workspaces.html" formmethod="get">{t(lang, 'delete-submit')}</button><a class="btn btn--ghost" href="settings.html">{t(lang, 'common-cancel')}</a></div>
</form>
</div>"""
    page("workspace-delete.html", t(lang, "delete-title", name=WS), body, active="settings",
         note="owner only. The button stays enabled (no JS); the server compares the typed name and returns 422 on mismatch.")


def build_misc():
    lang = "en"
    body = f"""
<section class="card narrow" style="padding:var(--space-6)">
  <h1>{t(lang, 'suspended-title')}</h1>
  <p>{t(lang, 'suspended-body')}</p>
  <p class="muted small">{t(lang, 'settings-workspace-id')}: <span class="mono">{WS_ID}</span></p>
  <p><a href="workspaces.html">{t(lang, 'error-404-action')}</a></p>
</section>"""
    # suspended: nav reduced to nothing but the header
    content = page  # noqa
    page("suspended.html", t(lang, "suspended-title"), body, shell=False,
         note="every /console/w/{ws}/* page renders this while suspended; POSTs return 409.")

    body = f"""
<div class="card stack">
  <h1>{t(lang, 'error-404-title')}</h1>
  <p>{t(lang, 'error-404-body')}</p>
  <p><a class="btn btn--primary" href="workspaces.html">{t(lang, 'error-404-action')}</a></p>
</div>"""
    page("not-found.html", t(lang, "error-404-title"), body, shell=False,
         note="also used for other workspaces' resources (never 403, never reveals existence).")


def build_index():
    groups = [
        ("Entry", [("login.html", "Sign in (session expired)"), ("workspaces.html", "Workspace picker"),
                   ("workspace-new.html", "Create workspace — invite code error")]),
        ("Onboarding", [("overview.html", "Overview — setup 3/6"), ("setup.html", "Setup guide"),
                        ("bot-empty.html", "Bot — not registered, invalid token error"),
                        ("bot-intent.html", "Bot — Message Content Intent off"),
                        ("agents-empty.html", "Agents — empty state")]),
        ("Daily use", [("overview-ready.html", "Overview — ready, quota 82%, model unavailable"),
                       ("agents.html", "Agents list"), ("agent-new.html", "Create agent — validation errors"),
                       ("agent-edit.html", "Edit agent — saved"), ("agent-delete.html", "Delete agent — confirm"),
                       ("bot.html", "Bot — connected"), ("bot-invalid.html", "Bot — invalid token"),
                       ("servers.html", "Servers & roles"), ("usage.html", "Usage"),
                       ("members.html", "Members — owner"), ("members-admin.html", "Members — admin (read-only)"),
                       ("settings.html", "Settings — owner"), ("workspace-delete.html", "Delete workspace — type name")]),
        ("Problems", [("quota-exhausted.html", "Monthly limit used up"), ("suspended.html", "Workspace suspended"),
                      ("not-found.html", "404")]),
        ("String length", [("overview.html", "Overview — English"), ("overview.zh-Hant.html", "Overview — 繁體中文"),
                           ("overview.ja.html", "Overview — 日本語")]),
    ]
    secs = "".join(
        f'<section class="card"><h2>{g}</h2><ul>' + "".join(f'<li><a href="{h}">{lbl}</a></li>' for h, lbl in items) + "</ul></section>"
        for g, items in groups)
    body = f"""
<h1>Console mockup</h1>
<p class="muted">Static mockup for <code>docs/console-ux.md</code>. All copy is rendered from <code>docs/console-ux/locales/*/console.ftl</code>. Forms don't submit (buttons just navigate). Toggle your OS dark mode to check the dark theme; narrow the window to 360px to check phone layout.</p>
<div class="grid">{secs}</div>"""
    doc = f"""<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="light dark"><title>Console mockup · Agents</title><link rel="stylesheet" href="console.css"></head>
<body><main id="main" class="main" style="max-width:var(--content-max);margin:0 auto">{body}</main></body></html>
"""
    (OUT / "index.html").write_text(doc, encoding="utf-8")


OUT.mkdir(parents=True, exist_ok=True)
build_login()
build_workspaces()
build_workspace_new()
build_overviews()
build_setup()
build_bot_pages()
build_servers()
build_agents()
build_agent_forms()
build_usage()
build_members(owner=True)
build_members(owner=False)
build_settings()
build_misc()
build_index()
print("ok", len(list(OUT.glob("*.html"))), "pages")
