import coreWasm from "@tinybrowser/wasm/dist/wasm/tinybrowser.core.wasm";
import core2Wasm from "@tinybrowser/wasm/dist/wasm/tinybrowser.core2.wasm";
import core3Wasm from "@tinybrowser/wasm/dist/wasm/tinybrowser.core3.wasm";
import { instantiate } from "@tinybrowser/wasm/instantiate";
import {
  type BrowserContext,
  type BrowserTab,
  type FetchLike,
  type FetchOutcome,
  type FetchRequest,
  type FrameEvent,
  type NavigationOptions,
  type PromptHandler,
  type TabState,
  type TinyBrowser,
  type Transport,
} from "@tinybrowser/wasm";
import {
  createWorkersModules,
  createWorkersTransport,
  createWorkersWasi,
  instantiateWorkers,
} from "@tinybrowser/wasm/workers";

import { executorFonts } from "./fonts.js";
import type { PageSnapshot } from "./navigation.js";
import {
  collectScrollMetrics,
  formatSnapshot,
  type SnapshotResult,
} from "./snapshot.js";
import {
  appendLogs,
  getSession,
  loadSnapshotState,
  loadStorageState,
  loadTabState,
  saveArtifact,
  saveSessionState,
  saveSnapshotState,
  type LogEntryInput,
  type SessionProfile,
  type SqlLike,
  type StoredSnapshot,
} from "./store.js";

const MAX_BODY_BYTES = 4 * 1024 * 1024;
const DEFAULT_VIEWPORT = {
  width: 1280,
  height: 800,
  deviceScaleFactor: 1,
} as const;
const SNAPSHOT_MAX_NODES = 2000;

class OwnerFetchTransport implements Transport {
  readonly #transports = new Map<bigint, Transport>();

  register(owner: bigint, fetch: FetchLike): void {
    if (this.#transports.has(owner)) {
      throw new Error(`fetch transport already registered for owner ${owner}`);
    }
    this.#transports.set(
      owner,
      createWorkersTransport({
        fetch: (url, init) => fetch(url, init),
        maxBodyBytes: MAX_BODY_BYTES,
      }),
    );
  }

  unregister(owner: bigint): void {
    this.#transports.delete(owner);
  }

  exchange(
    request: FetchRequest,
    signal: AbortSignal,
  ): Promise<FetchOutcome> {
    const transport = this.#transports.get(request.owner);
    if (transport === undefined) {
      return Promise.resolve({ tag: "err", val: "cancelled" });
    }
    return transport.exchange(request, signal);
  }
}

const ownerTransport = new OwnerFetchTransport();

function stableTabState(state: TabState): TabState {
  if (state.url !== "about:blank") return state;
  const entry = state.history[state.historyIndex];
  if (entry === undefined) return state;
  const url = entry.tag === "remote" ? entry.val : entry.val[0];
  if (url === state.url) return state;
  return { ...state, url };
}

let browserPromise: Promise<TinyBrowser> | undefined;

async function createBrowser(): Promise<TinyBrowser> {
  try {
    return await instantiateWorkers({
      instantiate,
      modules: createWorkersModules({
        core: coreWasm,
        core2: core2Wasm,
        core3: core3Wasm,
      }),
      wasi: createWorkersWasi(),
      transport: ownerTransport,
      fonts: executorFonts(),
    });
  } catch (error) {
    browserPromise = undefined;
    throw error;
  }
}

export function getBrowser(): Promise<TinyBrowser> {
  if (browserPromise === undefined) {
    browserPromise = createBrowser();
  }
  return browserPromise;
}

function promptHandler(policy: SessionProfile["dialogPolicy"]): PromptHandler {
  if (policy === "accept") {
    return (prompt) => ({
      tag: "accepted",
      val: prompt.defaultValue ?? "",
    });
  }
  return () => ({ tag: "dismissed" });
}

export function applyProfile(
  context: BrowserContext,
  tab: BrowserTab,
  profile: SessionProfile,
): void {
  for (const script of profile.initScripts ?? []) {
    context.addInitScript(script);
  }
  context.setPromptHandler(promptHandler(profile.dialogPolicy));
  const viewport = profile.viewport ?? DEFAULT_VIEWPORT;
  tab.setDeviceScaleFactor(viewport.deviceScaleFactor ?? 1);
  tab.setViewport(viewport.width, viewport.height);
  if (profile.extraHeaders !== undefined && profile.extraHeaders.length > 0) {
    tab.setExtraHeaders(
      profile.extraHeaders.map((header) => ({
        name: header.name,
        value: header.value,
      })),
    );
  }
  if (profile.blockedUrls !== undefined && profile.blockedUrls.length > 0) {
    tab.setBlockedUrls([...profile.blockedUrls]);
  }
}

function consoleLog(event: FrameEvent): LogEntryInput | undefined {
  switch (event.event.tag) {
    case "console":
      return {
        kind: "console",
        level: event.event.val[0],
        text: event.event.val[1],
      };
    case "exception-thrown": {
      const exception = event.event.val;
      return {
        kind: "pageerror",
        level: "error",
        text: `${exception.text} (${exception.filename}:${exception.line}:${exception.column})`,
      };
    }
    case "script-failed":
      return { kind: "pageerror", level: "error", text: "script failed" };
    case "fetch":
      return { kind: "network", level: "info", text: `fetch ${event.event.val}` };
    case "fetch-failed":
      return { kind: "network", level: "error", text: "fetch failed" };
    case "navigated":
      return { kind: "network", level: "info", text: `navigated ${event.event.val}` };
    case "navigation-failed":
      return {
        kind: "network",
        level: "error",
        text: `navigation failed: ${event.event.val}`,
      };
    default:
      return undefined;
  }
}

export function drainTabLogs(
  tab: BrowserTab,
  captured: readonly FrameEvent[] = [],
): LogEntryInput[] {
  const entries: LogEntryInput[] = [];
  for (const event of [...captured, ...tab.raw.events()]) {
    const entry = consoleLog(event);
    if (entry !== undefined) entries.push(entry);
  }
  return entries;
}

export function recentErrors(
  entries: readonly LogEntryInput[],
): LogEntryInput[] {
  return entries.filter(
    (entry) => entry.kind === "pageerror" || entry.level === "error",
  );
}

export interface CaptureSnapshotOptions {
  readonly maxChars?: number;
  readonly interactiveOnly?: boolean;
  readonly includeFrames?: boolean;
  readonly sql?: SqlLike;
  readonly sessionId?: string;
  readonly tabId?: string;
  readonly previous?: StoredSnapshot;
}

export interface CapturedSnapshot {
  readonly result: SnapshotResult;
  readonly handle?: string;
}

export function captureSnapshot(
  tab: BrowserTab,
  options: CaptureSnapshotOptions = {},
): CapturedSnapshot {
  const tree = tab.axTree({
    includeIgnored: false,
    includeText: true,
    maxNodes: SNAPSHOT_MAX_NODES,
    includeFrames: options.includeFrames === true,
  });
  const scroll = collectScrollMetrics(tab);
  const sql = options.sql;
  const sessionId = options.sessionId;
  const tabId = options.tabId;
  const stored = sql !== undefined && sessionId !== undefined && tabId !== undefined;
  const previous =
    options.previous ??
    (sql !== undefined && sessionId !== undefined && tabId !== undefined
      ? loadSnapshotState(sql, sessionId, tabId)
      : undefined);
  const result = formatSnapshot(
    {
      tree,
      url: tab.url(),
      title: tab.title(),
      scroll,
      ...(previous === undefined ? {} : { previous }),
    },
    {
      ...(options.maxChars === undefined ? {} : { maxChars: options.maxChars }),
      ...(options.interactiveOnly === undefined
        ? {}
        : { interactiveOnly: options.interactiveOnly }),
    },
  );

  let handle: string | undefined;
  if (
    stored &&
    result.truncated.text &&
    sql !== undefined &&
    sessionId !== undefined
  ) {
    handle = saveArtifact(sql, {
      sessionId,
      kind: "snapshot",
      content: result.fullText,
    }).handle;
  }
  if (
    stored &&
    sql !== undefined &&
    sessionId !== undefined &&
    tabId !== undefined
  ) {
    saveSnapshotState(sql, sessionId, tabId, {
      snapshotId: result.snapshotId,
      url: result.url,
      docGeneration: result.docGeneration,
      refs: result.refs,
      seenFingerprints: result.seenFingerprints,
      createdAt: Date.now(),
    });
  }
  return { result, ...(handle === undefined ? {} : { handle }) };
}

export interface SessionTabOptions {
  readonly sessionId: string;
  readonly tabId: string;
  readonly fetch: FetchLike;
  readonly userAgent?: string;
  readonly restore?: boolean;
  readonly navigation?: NavigationOptions;
}

export interface SessionTab {
  readonly context: BrowserContext;
  readonly tab: BrowserTab;
  readonly tabId: string;
  readonly storedState: TabState | undefined;
  drainLogs(): LogEntryInput[];
}

export type SessionTabWork<T> = (session: SessionTab) => Promise<T> | T;

export async function withSessionTab<T>(
  sql: SqlLike,
  options: SessionTabOptions,
  work: SessionTabWork<T>,
): Promise<T> {
  const engine = await getBrowser();
  const session = getSession(sql, options.sessionId);
  const profile = session?.profile ?? {};
  const storedState = loadTabState(sql, options.sessionId, options.tabId);
  const storageState = loadStorageState(sql, options.sessionId);
  const userAgent = options.userAgent ?? profile.userAgent;
  const context = engine.createContext({
    storageState,
    ...(userAgent === undefined ? {} : { userAgent }),
  });
  const tab = context.openTab();
  const owner = tab.owner();
  ownerTransport.register(owner, options.fetch);
  const captured: FrameEvent[] = [];
  tab.setEventListener((event) => {
    captured.push(event);
  });
  const drainLogs = (): LogEntryInput[] => {
    const events = [...captured];
    captured.length = 0;
    return drainTabLogs(tab, events);
  };

  let started = false;
  let result: T | undefined;
  let failure: { readonly error: unknown } | undefined;

  try {
    applyProfile(context, tab, profile);
    if (storedState !== undefined) {
      if (options.restore === true && storedState.url !== "about:blank") {
        const restored = await tab.restoreTabState(
          storedState,
          options.navigation ?? {},
        );
        if (!restored.ok) {
          throw new Error(
            `navigation failed: ${restored.reason}${restored.error === undefined ? "" : `: ${restored.error}`}`,
          );
        }
      } else {
        tab.importTabState(storedState);
      }
    }
    started = true;
    result = await work({
      context,
      tab,
      tabId: options.tabId,
      storedState,
      drainLogs,
    });
  } catch (error) {
    failure = { error };
  } finally {
    const pending = drainLogs();
    if (pending.length > 0) {
      try {
        appendLogs(sql, options.sessionId, options.tabId, pending);
      } catch (error) {
        if (failure === undefined) failure = { error };
      }
    }
    if (started) {
      try {
        saveSessionState(sql, {
          sessionId: options.sessionId,
          storageState: context.exportStorageState(),
          tab: {
            tabId: options.tabId,
            state: stableTabState(tab.exportTabState()),
          },
          userAgent: context.userAgent(),
        });
      } catch (error) {
        if (failure === undefined) failure = { error };
      }
    }
    try {
      tab.dispose();
      context.dispose();
    } finally {
      ownerTransport.unregister(owner);
    }
  }

  if (failure !== undefined) throw failure.error;
  return result as T;
}

export interface EphemeralTabOptions<T> {
  readonly fetch: FetchLike;
  readonly profile?: SessionProfile;
  readonly work: (tab: BrowserTab) => Promise<T> | T;
}

export async function withEphemeralTab<T>(
  options: EphemeralTabOptions<T>,
): Promise<T> {
  const engine = await getBrowser();
  const profile = options.profile ?? {};
  const context = engine.createContext(
    profile.userAgent === undefined
      ? {}
      : { userAgent: profile.userAgent },
  );
  const tab = context.openTab();
  const owner = tab.owner();
  ownerTransport.register(owner, options.fetch);

  let failure: { readonly error: unknown } | undefined;
  let result: T | undefined;
  try {
    applyProfile(context, tab, profile);
    result = await options.work(tab);
  } catch (error) {
    failure = { error };
  } finally {
    try {
      tab.dispose();
      context.dispose();
    } finally {
      ownerTransport.unregister(owner);
    }
  }

  if (failure !== undefined) throw failure.error;
  return result as T;
}

export function pageSnapshot(tab: BrowserTab): PageSnapshot {
  return { url: tab.url(), title: tab.title(), text: tab.text() };
}
