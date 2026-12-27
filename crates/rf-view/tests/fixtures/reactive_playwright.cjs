const { chromium, webkit } = require(process.env.RF_REACTIVE_PLAYWRIGHT);
const [origin, blockedProxy, entry] = process.argv.slice(2);
const engine = process.env.RF_REACTIVE_PLAYWRIGHT_BROWSER || "webkit";

async function run() {
  const proxy = { server: blockedProxy, bypass: "127.0.0.1" };
  const browser = await (engine === "chrome"
    ? chromium.launch({ channel: "chrome", proxy })
    : webkit.launch({ proxy }));
  try {
    const context = await browser.newContext({ serviceWorkers: "block" });
    await context.route("**/*", (route) => {
      if (new URL(route.request().url()).origin === origin) return route.continue();
      return route.abort();
    });
    const page = await context.newPage();
    await page.goto(origin + entry, { timeout: 10000 });
    await page.waitForFunction(() => {
      const result = document.querySelector("#result")?.textContent;
      return result === "passed" || result?.startsWith("failed:");
    }, null, { timeout: 15000 });
    const result = await page.locator("#result").textContent();
    if (result !== "passed") throw Error(result);
  } finally {
    await browser.close();
  }
}

run().catch((error) => {
  console.error(`Playwright fixture: ${error.message}`);
  process.exitCode = 1;
});
