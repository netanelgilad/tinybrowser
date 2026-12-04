import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { createServer } from "node:http";
import type { IncomingMessage, Server, ServerResponse } from "node:http";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

import { createTinyBrowser, DomNodeError } from "../dist/index.js";
import type {
  BrowserTab,
  DomRect,
  PromptHandler,
  PromptRequest,
  StorageState,
  TabState,
  TinyBrowser,
} from "../dist/index.js";
import { createNodeModuleLoader, createNodeTransport, createNodeWasi } from "../dist/node.js";
import { instantiate } from "../dist/wasm/tinybrowser.js";

const WASM_DIRECTORY = fileURLToPath(new URL("../dist/wasm/", import.meta.url));
const FONT_PATH = fileURLToPath(
  new URL("../../../crates/renderer/testdata/tiny.ttf", import.meta.url),
);

const LOGIN_PATH = "/login";
const APP_PATH = "/app";
const CHECK_PATH = "/check";
const RESTORE_PATH = "/restore";
const BOOT_PATH = "/boot";
const BOOT_TIMEOUT_PATH = "/boot-timeout";
const BOOT_STATE_PATH = "/boot-state";
const HANG_PATH = "/hang";
const AX_PATH = "/ax";
const BLOCKED_PATH = "/blocked";
const BLOCKED_SCRIPT_PATH = "/blocked.js";
const MODULE_PATH = "/module";
const MODULE_SCRIPT_PATH = "/module.js";
const MODULE_CHAIN_PATH = "/module-chain";
const MODULE_CHAIN_A_PATH = "/chain-a.js";
const MODULE_CHAIN_B_PATH = "/chain-b.js";
const MODULE_DYNAMIC_PATH = "/module-dynamic";
const MODULE_DYNAMIC_ROOT_PATH = "/dynamic-root.js";
const MODULE_DYNAMIC_LEAF_PATH = "/dynamic-leaf.js";
const ECHO_PATH = "/echo";
const MULTI_PATH = "/multi";

const AX_HTML = `<!doctype html>
<html>
<head><title>AX Page</title></head>
<body>
<button id="btn">Click</button>
<input id="email" value="hello">
<input id="agree" type="checkbox">
<select id="choice">
  <option value="a">Alpha</option>
  <option value="b">Beta</option>
</select>
<div id="shadow-host"></div>
<div id="box" style="width:50px;height:20px;background:red"></div>
<div style="height:1500px">tall</div>
<iframe srcdoc="<button id='child'>Child</button>"></iframe>
<script>
  const host = document.getElementById("shadow-host");
  const root = host.attachShadow({ mode: "open" });
  const shadow = document.createElement("button");
  shadow.textContent = "Shadow Action";
  shadow.style.display = "block";
  shadow.style.width = "140px";
  shadow.style.height = "32px";
  root.appendChild(shadow);
</script>
</body>
</html>`;

const MULTI_HTML = `<!doctype html>
<html>
<body>
<p id="mark">multi</p>
<script>
  window.__msg = null;
  window.__storage = null;
  window.__bc = null;
  addEventListener("message", (event) => {
    window.__msg = event.data;
  });
  addEventListener("storage", (event) => {
    window.__storage = event.key + "=" + event.newValue;
  });
  const channel = new BroadcastChannel("tb-live");
  channel.onmessage = (event) => {
    window.__bc = event.data;
  };
  window.__bcSend = () => channel.postMessage("broadcast-live");
  window.__ready = true;
</script>
</body>
</html>`;

interface LiveServer {
  server: Server;
  baseUrl: string;
  checkCookies: string[];
  requests: string[];
  hangStarted: () => boolean;
  close: () => Promise<void>;
}

let live: LiveServer;

const hangingResponses = new Set<ServerResponse>();

function appHtml(): string {
  return `<!doctype html>
<html>
  <body>
    <script>
      localStorage.setItem("token", "secret-123");
      localStorage.setItem("surrogate", "a\\uD800b");
      sessionStorage.setItem("step", "2");
      window.__idbDone = "pending";
      const open = indexedDB.open("tb_test", 1);
      open.onupgradeneeded = () => {
        open.result.createObjectStore("kv", { keyPath: "id" });
      };
      open.onerror = () => {
        window.__idbDone = "open-error:" + (open.error && open.error.name);
      };
      open.onsuccess = () => {
        const db = open.result;
        const transaction = db.transaction("kv", "readwrite");
        transaction.objectStore("kv").put({ id: "k1", val: "hello-idb" });
        transaction.oncomplete = () => {
          db.close();
          window.__idbDone = "ok";
        };
        transaction.onerror = () => {
          window.__idbDone = "transaction-error:" + (transaction.error && transaction.error.name);
        };
      };
    </script>
  </body>
</html>`;
}

async function startLiveServer(): Promise<LiveServer> {
  const checkCookies: string[] = [];
  const requests: string[] = [];
  let hangStarted = false;

  const server = createServer((request: IncomingMessage, response: ServerResponse) => {
    const url = request.url ?? "/";
    requests.push(url);
    if (url === AX_PATH) {
      response.writeHead(200, { "content-type": "text/html; charset=utf-8" });
      response.end(AX_HTML);
      return;
    }
    if (url === MULTI_PATH) {
      response.writeHead(200, { "content-type": "text/html; charset=utf-8" });
      response.end(MULTI_HTML);
      return;
    }
    if (url === BLOCKED_PATH) {
      response.writeHead(200, { "content-type": "text/html; charset=utf-8" });
      response.end(
        `<!doctype html><html><body><p id="mark">blocked page</p><script src="${BLOCKED_SCRIPT_PATH}"></script></body></html>`,
      );
      return;
    }
    if (url === BLOCKED_SCRIPT_PATH) {
      response.writeHead(200, { "content-type": "text/javascript" });
      response.end("window.__blockedScript = true;");
      return;
    }
    if (url === MODULE_PATH) {
      response.writeHead(200, { "content-type": "text/html; charset=utf-8" });
      response.end(
        `<!doctype html><html><body><p id="mark">module page</p><script type="module" src="${MODULE_SCRIPT_PATH}"></script></body></html>`,
      );
      return;
    }
    if (url === MODULE_SCRIPT_PATH) {
      response.writeHead(200, { "content-type": "text/javascript" });
      response.end(
        "document.getElementById('mark').dataset.moduleRan = 'yes';",
      );
      return;
    }
    if (url === MODULE_CHAIN_PATH) {
      response.writeHead(200, { "content-type": "text/html; charset=utf-8" });
      response.end(
        `<!doctype html><html><body><p id="mark">chain page</p><script type="module" src="${MODULE_CHAIN_A_PATH}"></script></body></html>`,
      );
      return;
    }
    if (url === MODULE_CHAIN_A_PATH) {
      response.writeHead(200, { "content-type": "text/javascript" });
      response.end(
        `import "${MODULE_CHAIN_B_PATH}";\ndocument.getElementById('mark').dataset.a = 'yes';\nwindow.__chainA = 'a';\n`,
      );
      return;
    }
    if (url === MODULE_CHAIN_B_PATH) {
      response.writeHead(200, { "content-type": "text/javascript" });
      response.end(
        "document.getElementById('mark').dataset.b = 'yes';\nwindow.__chainB = 'b';\n",
      );
      return;
    }
    if (url === MODULE_DYNAMIC_PATH) {
      response.writeHead(200, { "content-type": "text/html; charset=utf-8" });
      response.end(
        `<!doctype html><html><body><p id="mark">dynamic page</p><script type="module" src="${MODULE_DYNAMIC_ROOT_PATH}"></script></body></html>`,
      );
      return;
    }
    if (url === MODULE_DYNAMIC_ROOT_PATH) {
      response.writeHead(200, { "content-type": "text/javascript" });
      response.end(
        `import("${MODULE_DYNAMIC_LEAF_PATH}").then((module) => { document.getElementById('mark').dataset.dynamic = module.value; });\n`,
      );
      return;
    }
    if (url === MODULE_DYNAMIC_LEAF_PATH) {
      response.writeHead(200, { "content-type": "text/javascript" });
      response.end("export const value = 'leaf';\n");
      return;
    }
    if (url === "/timer-probe") {
      response.writeHead(200, { "content-type": "text/html; charset=utf-8" });
      response.end(
        `<!doctype html><html><body><p id="mark">timer</p><script>window.result = 'pending'; setTimeout("import('/timer-leaf.js').then(function () { window.result = 'ok'; }, function (error) { window.result = 'err:' + error.name; })", 0);</script></body></html>`,
      );
      return;
    }
    if (url === "/timer-leaf.js") {
      response.writeHead(200, { "content-type": "text/javascript" });
      response.end("export const value = 'timer-leaf';\n");
      return;
    }
    if (url === ECHO_PATH) {
      const probe = request.headers["x-probe"] ?? "";
      response.writeHead(200, { "content-type": "text/html; charset=utf-8" });
      response.end(
        `<!doctype html><html><body><p id="mark">${String(probe)}</p></body></html>`,
      );
      return;
    }
    if (url === LOGIN_PATH) {
      response.writeHead(302, {
        "set-cookie": [
          "auth=persist-1; HttpOnly; Path=/; Max-Age=3600; SameSite=Lax",
          "sid=sess-2; HttpOnly; Path=/",
        ],
        location: APP_PATH,
      });
      response.end();
      return;
    }
    if (url === APP_PATH) {
      response.writeHead(200, { "content-type": "text/html; charset=utf-8" });
      response.end(appHtml());
      return;
    }
    if (url === CHECK_PATH) {
      const cookie = request.headers.cookie ?? "";
      checkCookies.push(cookie);
      response.writeHead(200, { "content-type": "text/html; charset=utf-8" });
      response.end(
        `<!doctype html><html><body><div id="cookies">${cookie}</div></body></html>`,
      );
      return;
    }
    if (url === RESTORE_PATH) {
      response.writeHead(200, { "content-type": "text/html; charset=utf-8" });
      response.end(
        '<!doctype html><html><head><title>Restored title</title></head><body><p id="mark">restored page</p></body></html>',
      );
      return;
    }
    if (url === BOOT_PATH) {
      response.writeHead(200, { "content-type": "text/html; charset=utf-8" });
      response.end(`<!doctype html>
<html>
<body>
<p id="mark">booting</p>
<script>
  addEventListener("load", () => {
    const xhr = new XMLHttpRequest();
    xhr.open("GET", "${BOOT_STATE_PATH}");
    xhr.timeout = 5000;
    xhr.onloadend = () => {
      document.getElementById("mark").textContent = "booted:" + xhr.status;
    };
    xhr.send();
  });
</script>
</body>
</html>`);
      return;
    }
    if (url === BOOT_TIMEOUT_PATH) {
      response.writeHead(200, { "content-type": "text/html; charset=utf-8" });
      response.end(`<!doctype html>
<html>
<body>
<p id="mark">booting</p>
<script>
  addEventListener("load", () => {
    const xhr = new XMLHttpRequest();
    xhr.open("GET", "${HANG_PATH}");
    xhr.timeout = 300;
    xhr.ontimeout = () => {
      document.getElementById("mark").textContent = "timed-out";
    };
    xhr.send();
  });
</script>
</body>
</html>`);
      return;
    }
    if (url === BOOT_STATE_PATH) {
      setTimeout(() => {
        if (response.destroyed || response.writableEnded) return;
        response.writeHead(200, { "content-type": "text/plain" });
        response.end("state");
      }, 500);
      return;
    }
    if (url === HANG_PATH) {
      hangStarted = true;
      hangingResponses.add(response);
      response.on("close", () => hangingResponses.delete(response));
      return;
    }
    response.writeHead(404, { "content-type": "text/plain" });
    response.end("not found");
  });

  await new Promise<void>((resolve) => {
    server.listen(0, "127.0.0.1", resolve);
  });
  const address = server.address();
  if (address === null || typeof address === "string") {
    throw new Error("live server did not bind a TCP port");
  }

  return {
    server,
    baseUrl: `http://127.0.0.1:${address.port}`,
    checkCookies,
    requests,
    hangStarted: () => hangStarted,
    close: async () => {
      for (const response of [...hangingResponses]) response.destroy();
      hangingResponses.clear();
      server.closeAllConnections();
      await new Promise<void>((resolve) => server.close(() => resolve()));
    },
  };
}

interface LaunchOptions {
  loadFonts?: () => Promise<readonly Uint8Array[]>;
  onUserPrompt?: PromptHandler;
}

function launchBrowser(options: LaunchOptions = {}): Promise<TinyBrowser> {
  return createTinyBrowser({
    instantiate,
    module: createNodeModuleLoader(join(WASM_DIRECTORY, "tinybrowser.core.wasm")),
    wasi: createNodeWasi(),
    transport: createNodeTransport(),
    ...(options.loadFonts === undefined ? {} : { loadFonts: options.loadFonts }),
    ...(options.onUserPrompt === undefined
      ? {}
      : { onUserPrompt: options.onUserPrompt }),
  });
}

async function withBrowser<T>(
  run: (browser: TinyBrowser) => Promise<T>,
  options: LaunchOptions = {},
): Promise<T> {
  const browser = await launchBrowser(options);
  try {
    return await run(browser);
  } finally {
    browser.dispose();
  }
}

async function stepUntil(
  tab: BrowserTab,
  expression: string,
  done: (value: string) => boolean,
  attempts = 1_000,
): Promise<string> {
  let value = tab.eval(expression);
  for (let attempt = 0; attempt < attempts && !done(value); attempt += 1) {
    tab.step();
    value = tab.eval(expression);
    if (!done(value)) await new Promise((resolve) => setTimeout(resolve, 1));
  }
  return value;
}

async function waitFor(predicate: () => boolean, timeoutMs: number): Promise<void> {
  const deadline = performance.now() + timeoutMs;
  while (!predicate()) {
    if (performance.now() >= deadline) {
      throw new Error(`condition not met within ${timeoutMs}ms`);
    }
    await new Promise((resolve) => setTimeout(resolve, 5));
  }
}

function settle(tab: BrowserTab, attempts = 200): void {
  for (let attempt = 0; attempt < attempts; attempt += 1) {
    if (tab.step().settled) return;
  }
}

async function collectEvents(
  tab: BrowserTab,
  attempts = 20,
): Promise<ReturnType<BrowserTab["step"]>["events"]> {
  const events: ReturnType<BrowserTab["step"]>["events"] = [];
  for (let attempt = 0; attempt < attempts; attempt += 1) {
    const step = tab.step();
    events.push(...step.events);
    if (step.settled && step.delayMs === null) break;
    await new Promise((resolve) => setTimeout(resolve, 2));
  }
  return events;
}

beforeAll(async () => {
  live = await startLiveServer();
});

afterAll(async () => {
  await live.close();
});

describe("live Wasm integration", () => {
  test("storageState and tabState round-trip through a brand-new context and tab", async () => {
    await withBrowser(async (browser) => {
      const loginUrl = `${live.baseUrl}${LOGIN_PATH}`;
      const checkUrl = `${live.baseUrl}${CHECK_PATH}`;

      const context = browser.createContext();
      const tab = context.openTab("http://tinybrowser.invalid/", "");

      try {
        const navigation = await tab.goto(loginUrl, { waitUntil: "load" });
        expect(navigation.ok).toBe(true);
        expect(navigation.reason).toBe("load");
        expect(tab.url()).toBe(`${live.baseUrl}${APP_PATH}`);

        const idbDone = await stepUntil(
          tab,
          "window.__idbDone",
          (value) => value === "ok",
        );
        expect(idbDone).toBe("ok");

        const savedStorage = context.exportStorageState();
        const savedTab = tab.exportTabState();

        const auth = savedStorage.cookies.find((cookie) => cookie.name === "auth");
        expect(auth).toBeDefined();
        expect(auth).toMatchObject({
          name: "auth",
          value: "persist-1",
          path: "/",
          httpOnly: true,
          sameSite: "Lax",
        });
        expect(auth?.expires).toBeGreaterThan(0);

        const sid = savedStorage.cookies.find((cookie) => cookie.name === "sid");
        expect(sid).toBeDefined();
        expect(sid).toMatchObject({
          name: "sid",
          value: "sess-2",
          path: "/",
          httpOnly: true,
        });
        expect(sid?.expires).toBe(-1);

        const origin = savedStorage.origins.find(
          (candidate) => candidate.origin === live.baseUrl,
        );
        expect(origin).toBeDefined();
        expect(origin?.localStorage).toContainEqual({
          name: "token",
          value: "secret-123",
        });
        expect(origin?.localStorage).toContainEqual({
          name: "surrogate",
          value: "a\uD800b",
        });

        const indexedDbOrigin = savedStorage.indexedDB?.find(
          (candidate) => candidate.origin === live.baseUrl,
        );
        expect(indexedDbOrigin).toBeDefined();
        expect(indexedDbOrigin?.entries.length).toBeGreaterThan(0);
        expect(JSON.stringify(indexedDbOrigin?.entries)).toContain("k1");
        expect(JSON.stringify(indexedDbOrigin?.entries)).toContain("hello-idb");

        const sessionOrigin = savedTab.sessionStorage.find(
          (candidate) => candidate.origin === live.baseUrl,
        );
        expect(sessionOrigin).toBeDefined();
        expect(sessionOrigin?.entries).toContainEqual({ key: "step", value: "2" });

        expect(savedTab.history).toContainEqual({
          tag: "remote",
          val: loginUrl,
        });
        expect(savedTab.historyIndex).toBe(savedTab.history.length - 1);

        const roundTrippedStorage: StorageState = JSON.parse(
          JSON.stringify(savedStorage),
        );
        const roundTrippedTab: TabState = JSON.parse(JSON.stringify(savedTab));
        expect(roundTrippedStorage).toEqual(savedStorage);
        expect(roundTrippedTab).toEqual(savedTab);
        expect(JSON.stringify(savedStorage)).toContain('"value":"secret-123"');
        expect(JSON.stringify(savedStorage)).not.toContain('\\"secret-123\\"');
        expect(JSON.stringify(savedTab)).toContain('"value":"2"');
        expect(JSON.stringify(savedTab)).not.toContain('\\"2\\"');

        tab.dispose();
        context.dispose();

        const nextContext = browser.createContext({
          storageState: roundTrippedStorage,
        });
        const nextTab = nextContext.openTab("http://tinybrowser.invalid/", "");
        try {
          nextTab.importTabState(roundTrippedTab);
          const checkNavigation = await nextTab.goto(checkUrl, {
            waitUntil: "load",
          });
          expect(checkNavigation.ok).toBe(true);
          expect(checkNavigation.reason).toBe("load");

          const receivedCookies = live.checkCookies.at(-1) ?? "";
          expect(receivedCookies).toContain("auth=persist-1");
          expect(receivedCookies).toContain("sid=sess-2");
          expect(
            nextTab.eval("document.getElementById('cookies').textContent"),
          ).toBe(receivedCookies);

          expect(nextTab.eval("localStorage.getItem('token')")).toBe("secret-123");
          expect(
            nextTab.eval("localStorage.getItem('surrogate') === 'a\\uD800b'"),
          ).toBe("true");
          expect(nextTab.eval("sessionStorage.getItem('step')")).toBe("2");

          nextTab.eval(`(function () {
            window.__idbValue = "pending";
            const open = indexedDB.open("tb_test", 1);
            open.onerror = () => {
              window.__idbValue = "open-error:" + (open.error && open.error.name);
            };
            open.onsuccess = () => {
              const db = open.result;
              const transaction = db.transaction("kv");
              const get = transaction.objectStore("kv").get("k1");
              get.onsuccess = () => {
                db.close();
                window.__idbValue = get.result ? String(get.result.val) : "missing";
              };
              get.onerror = () => {
                window.__idbValue = "get-error";
              };
            };
            return "started";
          })()`);
          const idbValue = await stepUntil(
            nextTab,
            "window.__idbValue",
            (value) => value !== "pending" && value !== "started",
          );
          expect(idbValue).toBe("hello-idb");
        } finally {
          nextTab.dispose();
          nextContext.dispose();
        }
      } finally {
        tab.dispose();
        context.dispose();
      }
    });
  });

  test("restoreTabState loads the saved entry without growing history", async () => {
    await withBrowser(async (browser) => {
      const restoreUrl = `${live.baseUrl}${RESTORE_PATH}`;
      const context = browser.createContext();
      const tab = context.openTab();
      let saved: TabState;
      try {
        const navigation = await tab.goto(restoreUrl, { waitUntil: "load" });
        expect(navigation.ok).toBe(true);
        expect(tab.title()).toBe("Restored title");
        saved = tab.exportTabState();
        expect(saved.url).toBe(restoreUrl);
        expect(saved.historyIndex).toBe(saved.history.length - 1);
      } finally {
        tab.dispose();
        context.dispose();
      }

      const restoredContext = browser.createContext();
      const restored = restoredContext.openTab();
      try {
        const result = await restored.restoreTabState(saved, {
          waitUntil: "load",
        });
        expect(result.ok).toBe(true);
        expect(result.reason).toBe("load");
        expect(restored.url()).toBe(restoreUrl);
        expect(restored.title()).toBe("Restored title");
        expect(
          restored.eval("document.getElementById('mark').textContent"),
        ).toBe("restored page");

        const after = restored.exportTabState();
        expect(after.history).toEqual(saved.history);
        expect(after.historyIndex).toBe(saved.historyIndex);
        expect(after.history.length).toBe(saved.history.length);
      } finally {
        restored.dispose();
        restoredContext.dispose();
      }
    });
  });

  test("restoreTabState settles a boot XHR started after load", async () => {
    await withBrowser(async (browser) => {
      const bootUrl = `${live.baseUrl}${BOOT_PATH}`;
      const context = browser.createContext();
      const tab = context.openTab();
      let saved: TabState;
      try {
        const navigation = await tab.goto(bootUrl, { waitUntil: "load" });
        expect(navigation.ok).toBe(true);
        saved = tab.exportTabState();
      } finally {
        tab.dispose();
        context.dispose();
      }

      const restoredContext = browser.createContext();
      const restored = restoredContext.openTab();
      try {
        const result = await restored.restoreTabState(saved);
        expect(result.ok).toBe(true);
        expect(
          restored.eval("document.getElementById('mark').textContent"),
        ).toBe("booted:200");
      } finally {
        restored.dispose();
        restoredContext.dispose();
      }
    });
  });

  test("restoreTabState pumps a boot XHR until its timeout fires", async () => {
    await withBrowser(async (browser) => {
      const bootUrl = `${live.baseUrl}${BOOT_TIMEOUT_PATH}`;
      const context = browser.createContext();
      const tab = context.openTab();
      let saved: TabState;
      try {
        const navigation = await tab.goto(bootUrl, { waitUntil: "load" });
        expect(navigation.ok).toBe(true);
        saved = tab.exportTabState();
      } finally {
        tab.dispose();
        context.dispose();
      }

      const restoredContext = browser.createContext();
      const restored = restoredContext.openTab();
      try {
        const result = await restored.restoreTabState(saved);
        expect(result.ok).toBe(true);
        expect(
          restored.eval("document.getElementById('mark').textContent"),
        ).toBe("timed-out");
      } finally {
        restored.dispose();
        restoredContext.dispose();
      }
    });
  });

  test("fonts load lazily on render for an already-open tab", async () => {
    let fontCalls = 0;
    await withBrowser(
      async (browser) => {
        const context = browser.createContext();
        const tab = context.openTab(
          "http://tinybrowser.invalid/",
          "<!doctype html><p>before fonts</p>",
        );
        try {
          expect(fontCalls).toBe(0);

          const mounted = await tab.mount(
            "http://tinybrowser.invalid/",
            "<!doctype html><p>mounted before fonts</p>",
          );
          expect(mounted.ok).toBe(true);
          expect(fontCalls).toBe(0);
          expect(tab.eval("6 * 7")).toBe("42");
          expect(tab.text()).toBe("mounted before fonts");
          expect(fontCalls).toBe(0);

          const first = await tab.render(160, 80);
          expect(fontCalls).toBe(1);
          expect(first.width).toBe(160);
          expect(first.height).toBe(80);
          expect(first.rgba.length).toBe(160 * 80 * 4);

          const second = await tab.render(160, 80);
          expect(fontCalls).toBe(1);
          expect(second.rgba.length).toBe(160 * 80 * 4);
        } finally {
          tab.dispose();
          context.dispose();
        }
      },
      {
        loadFonts: async () => {
          fontCalls += 1;
          return [readFileSync(FONT_PATH)];
        },
      },
    );
  });

  test("evalBounded interrupts an infinite loop and survives a huge timeout", async () => {
    await withBrowser(async (browser) => {
      const context = browser.createContext();
      const tab = context.openTab("http://tb.test/", "<!doctype html><p>bounded");
      try {
        const started = performance.now();
        let interrupted: unknown;
        try {
          tab.evalBounded("while (true) {}", 50);
        } catch (error) {
          interrupted = error;
        }
        const elapsedMs = performance.now() - started;

        expect(interrupted).toBeInstanceOf(Error);
        expect(String(interrupted)).toContain("interrupted");
        expect(elapsedMs).toBeLessThan(500);
        expect(tab.eval("1 + 1")).toBe("2");
        expect(tab.evalBounded("21 + 21", Number.MAX_SAFE_INTEGER)).toBe("42");
      } finally {
        tab.dispose();
        context.dispose();
      }
    });
  });

  test("an AbortSignal stops the pump without cancelling the navigation exchange", async () => {
    await withBrowser(async (browser) => {
      const context = browser.createContext();
      const tab = context.openTab("http://tinybrowser.invalid/", "");
      try {
        const controller = new AbortController();
        const started = performance.now();
        const pending = tab.goto(`${live.baseUrl}${HANG_PATH}`, {
          signal: controller.signal,
        });

        await waitFor(live.hangStarted, 2_000);
        expect(browser.bridge.inFlightFor(tab.owner())).toBe(1);

        setTimeout(() => controller.abort(), 50);
        const result = await pending;
        const elapsedMs = performance.now() - started;

        expect(result.ok).toBe(false);
        expect(result.reason).toBe("aborted");
        expect(elapsedMs).toBeLessThan(2_000);
        const owner = tab.owner();
        expect(browser.bridge.inFlightFor(owner)).toBe(1);

        const owner = tab.owner();
        tab.dispose();
        expect(browser.bridge.inFlightFor(owner)).toBe(0);
      } finally {
        tab.dispose();
        context.dispose();
      }
    });
  });
});

const PNG_SIGNATURE = [137, 80, 78, 71, 13, 10, 26, 10];

function pngDimensions(bytes: Uint8Array): { width: number; height: number } {
  const view = new DataView(
    bytes.buffer,
    bytes.byteOffset,
    bytes.byteLength,
  );
  return { width: view.getUint32(16), height: view.getUint32(20) };
}

function findAx(
  tree: { nodes: Array<{ role: string; name?: string; handle: unknown }> },
  role: string,
  name?: string,
) {
  const node = tree.nodes.find(
    (candidate) =>
      candidate.role === role &&
      (name === undefined || candidate.name === name),
  );
  if (node === undefined) {
    throw new Error(`no ${role}${name === undefined ? "" : ` named ${name}`}`);
  }
  return node.handle as {
    frame: bigint;
    node: bigint;
    documentGeneration: bigint;
  };
}

describe("live Wasm 0.9.0 surface", () => {
  test("AX tree, DOM handles, frames, and stale handles", async () => {
    await withBrowser(async (browser) => {
      const context = browser.createContext();
      const tab = context.openTab();
      try {
        const mounted = await tab.mount("http://ax.test/", AX_HTML, {
          waitUntil: "load",
        });
        expect(mounted.ok).toBe(true);
        tab.setViewport(800, 600);
        settle(tab);

        const tree = tab.axTree();
        expect(tree.root).not.toBeUndefined();
        expect(tree.nodes.length).toBeGreaterThan(0);
        expect(tree.mutationEpoch).toBeGreaterThan(0n);

        const textbox = findAx(tree, "textbox");
        const checkbox = findAx(tree, "checkbox");
        const combobox = findAx(tree, "combobox");
        expect(checkbox).toBeDefined();
        expect(combobox).toBeDefined();

        const button = findAx(tree, "button", "Click");
        const shadow = findAx(tree, "button", "Shadow Action");
        expect(shadow.frame).toBe(0n);

        expect(tab.axTree({ maxNodes: 3 }).truncated).toBe(true);
        expect(tab.axTree({ includeText: false }).nodes.length).toBeLessThan(
          tree.nodes.length,
        );

        const axNode = tab.axNode(button);
        expect(axNode.role).toBe("button");
        expect(axNode.handle).toEqual(button);

        const state = tab.nodeState(textbox);
        expect(state.tagName).toBe("INPUT");
        expect(state.value).toBe("hello");
        expect(state.visible).toBe(true);
        expect(state.enabled).toBe(true);
        expect(state.editable).toBe(true);
        expect(state.focused).toBe(false);

        const attributes = tab.nodeAttributes(textbox);
        expect(attributes).toContainEqual(["id", "email"]);
        expect(attributes.some(([name]) => name === "value")).toBe(true);

        const box = tab.nodeBox(textbox);
        expect(box).not.toBeNull();
        expect(box?.width).toBeGreaterThan(0);
        expect(box?.height).toBeGreaterThan(0);
        const quads = tab.nodeQuads(textbox);
        expect(quads.length).toBeGreaterThan(0);
        const quad: DomRect | undefined = quads[0];
        expect(quad?.width).toBeGreaterThan(0);

        tab.scrollIntoView(button);
        tab.focusNode(textbox);
        expect(tab.nodeState(textbox).focused).toBe(true);

        const hit = tab.hitTest(5, 5);
        expect(hit).not.toBeNull();
        expect(tab.querySelector("#email")).toEqual(textbox);
        const inputs = tab.querySelectorAll("input");
        expect(inputs.length).toBe(2);
        expect(
          tab.querySelectorAll("option", combobox).length,
        ).toBeGreaterThan(0);

        const frames = tab.frames();
        expect(frames[0]).toEqual({ id: 0n, url: "http://ax.test/" });
        const child = frames.find((frame) => frame.id !== 0n);
        expect(child).toBeDefined();
        expect(child?.parent).toBe(0n);
        expect(
          tab.evalIn(child?.id ?? 0n, "document.body.textContent"),
        ).toBe("Child");

        const size = tab.contentSize();
        expect(size.height).toBeGreaterThanOrEqual(1200);
        expect(size.width).toBeGreaterThan(0);
        expect(tab.contentSize(child?.id ?? 0n).height).toBeGreaterThan(0);

        const generation = tab.documentGeneration();
        await tab.mount("http://ax.test/next", "<button>Next</button>", {
          waitUntil: "load",
        });
        expect(tab.documentGeneration()).not.toBe(generation);

        let stale: unknown;
        try {
          tab.nodeBox(textbox);
        } catch (error) {
          stale = error;
        }
        expect(stale).toBeInstanceOf(DomNodeError);
        expect((stale as DomNodeError).code).toBe("stale");

        let missing: unknown;
        try {
          tab.nodeState({
            frame: 0n,
            node: 18_446_744_073_709_551_615n,
            documentGeneration: tab.documentGeneration(),
          });
        } catch (error) {
          missing = error;
        }
        expect(missing).toBeInstanceOf(DomNodeError);
        expect((missing as DomNodeError).code).toBe("missing");
      } finally {
        tab.dispose();
        context.dispose();
      }
    });
  });

  test("events, bindings, init scripts, and stop-loading", async () => {
    await withBrowser(async (browser) => {
      const context = browser.createContext();
      const tab = context.openTab("http://events.test/", "<p>events</p>");
      try {
        const contextScript = context.addInitScript(
          "window.__contextInit = (window.__contextInit || 0) + 1;",
        );
        expect(typeof contextScript).toBe("bigint");
        const tabScript = tab.addInitScript(
          "window.__tabInit = (window.__tabInit || 0) + 1;",
        );
        expect(typeof tabScript).toBe("bigint");

        const mounted = await tab.mount(
          "http://init.test/",
          "<p>init</p>",
        );
        expect(mounted.ok).toBe(true);
        expect(tab.eval("window.__contextInit")).toBe("1");
        expect(tab.eval("window.__tabInit")).toBe("1");

        context.removeInitScript(contextScript);
        tab.removeInitScript(tabScript);
        await tab.mount("http://init.test/second", "<p>second</p>");
        expect(tab.eval("typeof window.__contextInit")).toBe("undefined");
        expect(tab.eval("typeof window.__tabInit")).toBe("undefined");

        tab.addBinding("probe");
        tab.eval("console.log('hello-live')");
        tab.eval("probe('payload-live')");
        tab.eval(
          "setTimeout(function () { throw new Error('boom-live') }, 0)",
        );
        const events = await collectEvents(tab);

        const consoleEvent = events.find((event) => event.event.tag === "console");
        expect(consoleEvent).toBeDefined();
        if (consoleEvent?.event.tag === "console") {
          expect(consoleEvent.event.val[0]).toBe("log");
          expect(consoleEvent.event.val[1]).toContain("hello-live");
        }

        const bindingEvent = events.find((event) => event.event.tag === "binding");
        expect(bindingEvent).toBeDefined();
        if (bindingEvent?.event.tag === "binding") {
          expect(bindingEvent.event.val[0]).toBe("probe");
          expect(bindingEvent.event.val[1]).toContain("payload-live");
        }

        const exceptionEvent = events.find(
          (event) => event.event.tag === "exception-thrown",
        );
        expect(exceptionEvent).toBeDefined();
        if (exceptionEvent?.event.tag === "exception-thrown") {
          expect(exceptionEvent.event.val.text).toContain("boom-live");
        }

        tab.stopLoading();
        const stepped = tab.step();
        expect(
          stepped.events.some((event) => event.event.tag === "load-stopped"),
        ).toBe(true);
      } finally {
        tab.dispose();
        context.dispose();
      }
    });
  });

  test("screenshot formats and render preserving the live viewport", async () => {
    await withBrowser(async (browser) => {
      const context = browser.createContext();
      const tab = context.openTab(
        "http://shot.test/",
        "<!doctype html><html><body style='margin:0;background:#ff0000'>" +
          "<div style='width:400px;height:300px;background:#00ff00'></div>" +
          "</body></html>",
      );
      try {
        tab.setViewport(320, 240);
        settle(tab);

        const png = await tab.screenshot({ width: 100, height: 80 });
        expect(Array.from(png.subarray(0, 8))).toEqual(PNG_SIGNATURE);
        expect(pngDimensions(png)).toEqual({ width: 100, height: 80 });

        const jpeg = await tab.screenshot({
          width: 64,
          height: 48,
          format: { tag: "jpeg", quality: 75 },
        });
        expect(Array.from(jpeg.subarray(0, 2))).toEqual([0xff, 0xd8]);

        const clipped = await tab.screenshot({
          width: 100,
          height: 80,
          clip: { x: 10, y: 5, width: 20, height: 15 },
          omitBackground: true,
        });
        expect(pngDimensions(clipped)).toEqual({ width: 20, height: 15 });

        expect((await tab.screenshot({ width: 100, height: 80 })).length).toBeGreaterThan(
          24,
        );

        expect(tab.eval("String(window.innerWidth)")).toBe("320");
        const rendered = await tab.render(80, 60);
        expect(rendered.width).toBe(80);
        expect(rendered.height).toBe(60);
        expect(rendered.rgba.length).toBe(80 * 60 * 4);
        expect(tab.eval("String(window.innerWidth)")).toBe("320");
      } finally {
        tab.dispose();
        context.dispose();
      }
    });
  });

  test("device scale factor scales the live viewport captures", async () => {
    await withBrowser(async (browser) => {
      const context = browser.createContext();
      const tab = context.openTab(
        "http://dsf.test/",
        "<!doctype html><html><body style='margin:0;background:#ff0000'>" +
          "<style>@media (resolution: 2dppx){body{background:#0000ff}}</style>" +
          "</body></html>",
      );
      try {
        tab.setViewport(160, 120);
        tab.setDeviceScaleFactor(2);
        settle(tab);

        expect(tab.deviceScaleFactor()).toBe(2);
        expect(tab.eval("String(window.devicePixelRatio)")).toBe("2");
        expect(
          tab.eval("String(matchMedia('(resolution: 2dppx)').matches)"),
        ).toBe("true");

        const rendered = await tab.render(160, 120);
        expect(rendered.width).toBe(320);
        expect(rendered.height).toBe(240);
        expect(rendered.rgba.length).toBe(320 * 240 * 4);

        const png = await tab.screenshot({ width: 160, height: 120 });
        expect(pngDimensions(png)).toEqual({ width: 320, height: 240 });
        const clipped = await tab.screenshot({
          width: 160,
          height: 120,
          clip: { x: 10, y: 5, width: 20, height: 15 },
        });
        expect(pngDimensions(clipped)).toEqual({ width: 40, height: 30 });

        tab.setDeviceScaleFactor(1);
        expect(tab.eval("String(window.devicePixelRatio)")).toBe("1");
        expect(pngDimensions(await tab.screenshot({ width: 160, height: 120 }))).toEqual(
          { width: 160, height: 120 },
        );
        expect(() => tab.setDeviceScaleFactor(0)).toThrow();
      } finally {
        tab.dispose();
        context.dispose();
      }
    });
  });

  test("extra headers, blocked URLs, and cache controls", async () => {
    await withBrowser(async (browser) => {
      const context = browser.createContext();
      const tab = context.openTab();
      try {
        tab.setExtraHeaders([{ name: "x-probe", value: "on" }]);
        const echoed = await tab.goto(`${live.baseUrl}${ECHO_PATH}`, {
          waitUntil: "load",
        });
        expect(echoed.ok).toBe(true);
        expect(
          tab.eval("document.getElementById('mark').textContent"),
        ).toBe("on");
        tab.setExtraHeaders([]);

        const before = live.requests.length;
        tab.setBlockedUrls([`${live.baseUrl}${BLOCKED_SCRIPT_PATH}`]);
        const blockedPage = await tab.goto(`${live.baseUrl}${BLOCKED_PATH}`, {
          waitUntil: "load",
        });
        expect(blockedPage.ok).toBe(true);
        settle(tab);
        expect(tab.eval("typeof window.__blockedScript")).toBe("undefined");
        expect(live.requests.slice(before)).not.toContain(
          BLOCKED_SCRIPT_PATH,
        );

        tab.setBlockedUrls([`${live.baseUrl}${BLOCKED_PATH}`]);
        const blockedNavigation = await tab.goto(
          `${live.baseUrl}${BLOCKED_PATH}`,
        );
        expect(blockedNavigation.ok).toBe(false);
        tab.setBlockedUrls([]);

        context.clearCache();
        context.setCacheDisabled(true);
        const disabled = await tab.goto(`${live.baseUrl}${ECHO_PATH}`, {
          waitUntil: "load",
        });
        expect(disabled.ok).toBe(true);
        context.setCacheDisabled(false);
      } finally {
        tab.dispose();
        context.dispose();
      }
    });
  });

  test("an external module script does not stall navigation", async () => {
    await withBrowser(async (browser) => {
      const context = browser.createContext();
      const tab = context.openTab("http://module.test/");
      try {
        const navigation = await tab.goto(`${live.baseUrl}${MODULE_PATH}`, {
          waitUntil: "load",
          timeoutMs: 5_000,
        });
        expect(navigation.ok).toBe(true);
        expect(navigation.reason).toBe("load");
        expect(navigation.elapsedMs).toBeLessThan(5_000);
        expect(tab.eval("document.getElementById('mark').textContent")).toBe(
          "module page",
        );
        expect(
          tab.eval("document.getElementById('mark').dataset.moduleRan"),
        ).toBe("yes");
      } finally {
        tab.dispose();
        context.dispose();
      }
    });
  });

  test("a static module import chain runs every module", async () => {
    await withBrowser(async (browser) => {
      const context = browser.createContext();
      const tab = context.openTab("http://module.test/");
      try {
        const navigation = await tab.goto(
          `${live.baseUrl}${MODULE_CHAIN_PATH}`,
          { waitUntil: "load", timeoutMs: 5_000 },
        );
        expect(navigation.ok).toBe(true);
        expect(navigation.reason).toBe("load");
        expect(tab.eval("window.__chainA")).toBe("a");
        expect(tab.eval("window.__chainB")).toBe("b");
        expect(tab.eval("document.getElementById('mark').dataset.a")).toBe(
          "yes",
        );
        expect(tab.eval("document.getElementById('mark').dataset.b")).toBe(
          "yes",
        );
      } finally {
        tab.dispose();
        context.dispose();
      }
    });
  });

  test("a dynamic import resolves after the module script runs", async () => {
    await withBrowser(async (browser) => {
      const context = browser.createContext();
      const tab = context.openTab("http://module.test/");
      try {
        const navigation = await tab.goto(
          `${live.baseUrl}${MODULE_DYNAMIC_PATH}`,
          { waitUntil: "load", timeoutMs: 5_000 },
        );
        expect(navigation.ok).toBe(true);
        const value = await stepUntil(
          tab,
          "document.getElementById('mark').dataset.dynamic || ''",
          (result) => result === "leaf",
        );
        expect(value).toBe("leaf");
      } finally {
        tab.dispose();
        context.dispose();
      }
    });
  });

  test("a timer-string dynamic import resolves", async () => {
    await withBrowser(async (browser) => {
      const context = browser.createContext();
      const tab = context.openTab("http://module.test/");
      try {
        await tab.goto(`${live.baseUrl}/timer-probe`, {
          waitUntil: "load",
          timeoutMs: 5_000,
        });
        const value = await stepUntil(
          tab,
          "window.result || 'missing'",
          (result) => result !== "pending" && result !== "missing",
        );
        expect(value).toBe("ok");
      } finally {
        tab.dispose();
        context.dispose();
      }
    });
  });

  test("input modifiers, touch, file input, and user prompts", async () => {
    const prompts: PromptRequest[] = [];
    await withBrowser(
      async (browser) => {
        const context = browser.createContext();
        const tab = context.openTab(
          "http://input.test/",
          `<!doctype html><html><body>
           <input id="keys">
           <input id="file" type="file">
           <div id="box" style="width:200px;height:100px;background:#cccccc"></div>
           <script>
             window.__key = null;
             window.__touch = null;
             window.__files = null;
             document.getElementById("keys").addEventListener("keydown", function (event) {
               window.__key = event.key + ":" + event.shiftKey + ":" + event.isTrusted;
             });
             document.addEventListener("pointerdown", function (event) {
               window.__touch = event.pointerType + ":" + event.isTrusted;
             }, true);
             document.getElementById("file").addEventListener("change", function (event) {
               const files = event.target.files;
               window.__files = files.length + ":" + files[0].name + ":" + files[0].type;
             });
           </script>
           </body></html>`,
        );
        try {
          const keys = tab.querySelector("#keys");
          expect(keys).not.toBeNull();
          if (keys !== null) tab.focusNode(keys);
          tab.dispatchInput({
            tag: "key-down",
            val: { key: "A", modifiers: 8 },
          });
          tab.dispatchInput({
            tag: "key-up",
            val: { key: "A", modifiers: 8 },
          });
          tab.step();
          expect(tab.eval("String(window.__key)")).toBe("A:true:true");

          tab.dispatchInput({
            tag: "touch-start",
            val: { x: 40, y: 80, button: 0 },
          });
          tab.dispatchInput({
            tag: "touch-end",
            val: { x: 40, y: 80, button: 0 },
          });
          tab.step();
          expect(tab.eval("String(window.__touch)")).toBe("touch:true");

          tab.setFileInput("#file", [
            {
              name: "note.txt",
              data: new TextEncoder().encode("hello"),
              mimeType: "text/plain",
              lastModified: 5n,
            },
          ]);
          tab.step();
          expect(tab.eval("String(window.__files)")).toBe(
            "1:note.txt:text/plain",
          );

          expect(tab.eval("prompt('Question', 'seed')")).toBe("typed-live");
          expect(tab.eval("confirm('Continue?')")).toBe("true");
          expect(tab.eval("alert('Notice'); 'after'")).toBe("after");
          expect(prompts.map((prompt) => prompt.kind)).toEqual([
            "prompt",
            "confirm",
            "alert",
          ]);
          expect(prompts[0]).toMatchObject({
            frame: 0n,
            kind: "prompt",
            message: "Question",
            defaultValue: "seed",
          });
          expect(prompts[1]?.defaultValue).toBeUndefined();
          expect(prompts[2]?.message).toBe("Notice");

          tab.setPromptHandler(() => ({ tag: "dismissed" }));
          expect(tab.eval("prompt('Again', 'x')")).toBe("");
        } finally {
          tab.dispose();
          context.dispose();
        }
      },
      {
        onUserPrompt: (prompt) => {
          prompts.push(prompt);
          switch (prompt.kind) {
            case "alert":
              return { tag: "accepted", val: undefined };
            case "confirm":
              return { tag: "accepted", val: "" };
            case "prompt":
              return { tag: "accepted", val: "typed-live" };
            default: {
              const exhaustive: never = prompt.kind;
              return exhaustive;
            }
          }
        },
      },
    );
  });

  test("window.open, cross-tab messaging, storage events, and close", async () => {
    await withBrowser(async (browser) => {
      const context = browser.createContext();
      const opener = context.openTab();
      try {
        const opened = await opener.goto(`${live.baseUrl}${MULTI_PATH}`, {
          waitUntil: "load",
        });
        expect(opened.ok).toBe(true);

        opener.eval("window.__child = window.open('/multi', 'child'); 1");
        const tabs = context.takeOpenedTabs();
        expect(tabs).toHaveLength(1);
        const entry = tabs[0];
        expect(entry).toBeDefined();
        if (entry === undefined) throw new Error("missing opened tab");
        expect(typeof entry.id).toBe("bigint");
        const openerId = opener.windowId();
        expect(typeof openerId).toBe("bigint");
        expect(entry.opener).toBe(openerId ?? undefined);
        expect(entry.tab.windowId()).toBe(entry.id);
        expect(entry.tab.windowOpener()).toBe(openerId);
        expect(context.takeOpenedTabs()).toEqual([]);

        const popup = entry.tab;
        const ready = await stepUntil(
          popup,
          "String(window.__ready)",
          (value) => value === "true",
        );
        expect(ready).toBe("true");

        opener.eval("window.__child.postMessage('hello-live', '*')");
        popup.step();
        expect(popup.eval("String(window.__msg)")).toBe("hello-live");

        opener.eval("window.__bcSend()");
        popup.step();
        expect(popup.eval("String(window.__bc)")).toBe("broadcast-live");

        opener.eval("localStorage.setItem('live-key', 'live-value')");
        popup.step();
        expect(popup.eval("String(window.__storage)")).toBe(
          "live-key=live-value",
        );

        popup.eval("window.close()");
        expect(popup.isClosed()).toBe(true);
        expect(context.takeClosedTabs()).toContain(entry.id);
        expect(context.takeClosedTabs()).toEqual([]);

        opener.eval("window.open('/multi', 'detached', 'noopener')");
        const detachedEntry = context.takeOpenedTabs()[0];
        expect(detachedEntry).toBeDefined();
        expect(detachedEntry?.opener).toBeUndefined();
        if (detachedEntry !== undefined) {
          expect(detachedEntry.tab.windowOpener()).toBeNull();
          await stepUntil(
            detachedEntry.tab,
            "String(window.__ready)",
            (value) => value === "true",
          );
          expect(
            detachedEntry.tab.eval("String(window.opener === null)"),
          ).toBe("true");
          detachedEntry.tab.dispose();
        }
      } finally {
        opener.dispose();
        context.dispose();
      }
    });
  });
});

describe("live Wasm time zone", () => {
  test("Date and Intl use the host zone by default", async () => {
    await withBrowser(async (browser) => {
      const context = browser.createContext();
      const tab = context.openTab();
      try {
        await tab.mount("http://zone.test/", "<!doctype html><title>zone</title>", {
          waitUntil: "load",
        });
        expect(tab.eval("new Date(0).getTimezoneOffset()")).toBe(
          String(new Date(0).getTimezoneOffset()),
        );
      } finally {
        tab.dispose();
        context.dispose();
      }
    });
  });

  test("an explicit context time zone backs Date and Intl", async () => {
    await withBrowser(async (browser) => {
      const context = browser.createContext({ timeZone: "Asia/Jakarta" });
      const tab = context.openTab();
      try {
        await tab.mount("http://zone.test/", "<!doctype html><title>zone</title>", {
          waitUntil: "load",
        });
        expect(tab.eval("new Date(0).getTimezoneOffset()")).toBe("-420");
        expect(tab.eval("new Date(0).toString()")).toBe(
          "Thu Jan 01 1970 07:00:00 GMT+0700",
        );
        expect(tab.eval("new Date(2026, 11, 5).toISOString()")).toBe(
          "2026-12-04T17:00:00.000Z",
        );
        expect(tab.eval("Intl.DateTimeFormat().resolvedOptions().timeZone")).toBe(
          "Asia/Jakarta",
        );
      } finally {
        tab.dispose();
        context.dispose();
      }
    });
  });
});
