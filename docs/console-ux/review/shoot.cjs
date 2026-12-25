// Screenshots of the console preview (crates/web/examples/console_preview.rs)
// for the UX review. Runs inside the zenika/alpine-chrome:with-puppeteer
// image, so no browser or debugging port is exposed on the host:
//
//   cargo run -p agents-web --example console_preview &
//   docker run --rm --network host -e NODE_PATH=/usr/src/app/node_modules \
//     -v "$(pwd)/docs/console-ux/review:/work" zenika/alpine-chrome:with-puppeteer \
//     node /work/shoot.cjs /work/out [filter]
//
// Writes <out>/<page>.<lang>.<desktop|phone>[.dark].png (full page).
// `filter` (optional) is a substring of the page name.
"use strict";
const puppeteer = require("puppeteer");
const fs = require("fs");
const path = require("path");

const BASE = process.env.PREVIEW_BASE || "http://127.0.0.1:8091";
const ONB = "00000000-0000-4000-8000-000000000101";
const ACME = "00000000-0000-4000-8000-000000000102";
const QUOTA = "00000000-0000-4000-8000-000000000103";
const SUSP = "00000000-0000-4000-8000-000000000104";
const BAD = "00000000-0000-4000-8000-000000000105";
const INTENT = "00000000-0000-4000-8000-000000000106";
const EMPTY = "00000000-0000-4000-8000-000000000107";
const ADMIN_ID = "100000000000000002";
const w = (id, rest = "") => `console/w/${id}${rest}`;

// [name, persona, path]; a path starting with "post/" is sent as a form POST.
const PAGES = [
  ["landing", "anon", ""],
  ["landing-signed-in", "owner", ""],
  ["login", "anon", "console/login?reason=expired"],
  ["workspaces", "owner", "console/workspaces"],
  ["workspace-new-errors", "owner", "post/console/workspaces?code=&name="],
  ["overview-onboarding", "owner", w(ONB)],
  ["overview-ready", "owner", w(ACME)],
  ["overview-quota-exhausted", "owner", w(QUOTA)],
  ["overview-bot-invalid", "owner", w(BAD)],
  ["overview-intent", "owner", w(INTENT)],
  ["overview-empty", "owner", w(EMPTY)],
  ["suspended", "owner", w(SUSP)],
  ["setup", "owner", w(ONB, "/setup")],
  ["bot-empty-error", "owner", "post/" + w(EMPTY, "/bot") + "?token=abc"],
  ["bot-connected", "owner", w(ACME, "/bot")],
  ["bot-intent", "owner", w(INTENT, "/bot")],
  ["bot-invalid", "owner", w(BAD, "/bot")],
  ["bot-remove", "owner", w(ACME, "/bot/remove")],
  ["servers", "owner", w(ACME, "/servers")],
  ["servers-onboarding", "owner", w(ONB, "/servers")],
  ["servers-error", "owner", "post/" + w(ACME, "/servers") + "?guild_id=12ab"],
  ["agents", "owner", w(ACME, "/agents")],
  ["agents-empty", "owner", w(EMPTY, "/agents")],
  ["agent-new-errors", "owner",
    "post/" + w(ACME, "/agents") + "?name=&slug=Bad%20Slug&model=&effort=medium&network=none&cpus=9"],
  ["agent-edit-model-gone", "owner", w(ACME, "/agents/legacy")],
  ["agent-edit-disabled", "owner", w(ACME, "/agents/ops")],
  ["agent-delete", "owner", w(ACME, "/agents/writer/delete")],
  ["agent-schedules", "owner", w(ACME, "/agents/writer")],
  ["schedule-new", "owner", w(ACME, "/agents/writer/schedules/new")],
  ["schedule-new-errors", "owner",
    "post/" + w(ACME, "/agents/writer/schedules") + "?prompt=&cron=*%20*%20*%20*%20*&timezone=Asia/Taipei&delivery=channel:42"],
  ["usage", "owner", w(ACME, "/usage")],
  ["usage-exhausted", "owner", w(QUOTA, "/usage")],
  ["usage-empty", "owner", w(EMPTY, "/usage")],
  ["settings-keys", "owner", w(ACME, "/settings")],
  ["settings-keys-invalid", "owner", w(QUOTA, "/settings")],
  ["settings-key-error", "owner", "post/" + w(ACME, "/settings/model-keys/anthropic") + "?key=sk-ant-BAD-preview"],
  ["settings-key-remove", "owner", w(ACME, "/settings/model-keys/openai/remove")],
  ["agent-new-models", "owner", w(ACME, "/agents/new")],
  ["agent-edit-gpt", "owner", w(ACME, "/agents/gpt-helper")],
  ["usage-mixed", "owner", w(ACME, "/usage")],
  ["members", "owner", w(ACME, "/members")],
  ["members-admin", "admin", w(ACME, "/members")],
  ["member-remove", "owner", w(ACME, `/members/${ADMIN_ID}/remove`)],
  ["settings", "owner", w(ACME, "/settings")],
  ["settings-admin", "admin", w(ACME, "/settings")],
  ["workspace-delete-error", "owner", "post/" + w(ACME, "/delete") + "?confirm_name=Acme"],
  ["not-found", "owner", "console/w/" + ACME + "/nope"],
];
const LANGS = (process.env.LANGS || "en,zh-Hant,ja").split(",");
const WIDTHS = { desktop: 1280, phone: 360 };
const DARK = process.env.DARK === "1";

(async () => {
  const out = process.argv[2] || "/work/out";
  const filter = process.argv[3] || "";
  fs.mkdirSync(out, { recursive: true });
  const browser = await puppeteer.launch({
    executablePath: process.env.PUPPETEER_EXECUTABLE_PATH,
    args: ["--no-sandbox", "--disable-dev-shm-usage", "--hide-scrollbars"],
  });
  const page = await browser.newPage();
  await page.emulateMediaFeatures([
    { name: "prefers-color-scheme", value: DARK ? "dark" : "light" },
  ]);
  for (const [name, persona, p] of PAGES) {
    if (filter && !name.includes(filter)) continue;
    for (const lang of LANGS) {
      for (const [wname, width] of Object.entries(WIDTHS)) {
        await page.setViewport({ width, height: 800, deviceScaleFactor: 1, isMobile: width < 640 });
        const url = `${BASE}/_preview/${persona}/${lang}/${p}`;
        const resp = await page.goto(url, { waitUntil: "load" });
        const file = path.join(out, `${name}.${lang}.${wname}${DARK ? ".dark" : ""}.png`);
        await page.screenshot({ path: file, fullPage: true });
        const overflow = await page.evaluate(
          (w) => document.documentElement.scrollWidth > w,
          width,
        );
        console.log(`${resp.status()} ${overflow ? "H-OVERFLOW " : ""}${file}`);
      }
    }
  }
  await browser.close();
})().catch((e) => {
  console.error(e);
  process.exit(1);
});
